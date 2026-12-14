// Soundboard tab — the pure model (views/soundboard-model.js).
//
// What this file protects:
//  - the server answer is read in the member's order, whatever order its
//    arrays come in, and a sound whose category vanished is shown unsorted;
//  - the sections on screen: every category in order, then « Sans catégorie »,
//    the search (case and accents ignored), the favorites filter and the three
//    sorts; a filter hides the empty sections;
//  - dragging is offered only on the member's own order, unfiltered, with
//    write access;
//  - moves (drag and drop, and the keyboard's up/down) give the exact order
//    `PUT /overlay/soundboard/order` must receive, and a no-op is no move;
//  - `PUT …/entries/{itemId}` writes every setting of a sound: a body built
//    for one change keeps the other two (an absent field resets on the server);
//  - only the board's audios and videos that are not already sounds can be
//    added;
//  - who may use the tab: guests and devices without member cannot, a
//    read-only session (or a server refusal) only plays;
//  - every error of docs/rust/server-overlay.md §7.7 reads in French, the
//    engine's errors too, and the shortcut check and lost-shortcut reasons
//    name what took the shortcut;
//  - a sound is fetched while it plays, nothing of it is kept on the device:
//    a `not_cached` refusal says the sound is still prepared by the server
//    (or unavailable), never that it is downloading to this device;
//  - playback, cache and conflict payloads of the shell are read defensively.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import {
  ERROR_MESSAGES,
  SORT_LABELS,
  SOURCE_LABELS,
  VOLUME_DEFAULT,
  accessOf,
  cacheStateOf,
  cacheSummary,
  canReorder,
  checkRefusal,
  clampVolume,
  commandErrorCode,
  conflictFor,
  entryBody,
  errorMessage,
  formatVolume,
  importFailedEntry,
  lostReason,
  lostShortcuts,
  padCacheState,
  moveCategory,
  moveEntry,
  normalizeSoundboard,
  orderBody,
  playErrorMessage,
  playingOf,
  sections,
  stepCategory,
  stepEntry,
  titleOf,
  transportState,
  unavailableMessage,
  validCategoryName,
} from '../../web/app/views/soundboard-model.js';

function entry(itemId, categoryId, position, item = {}, settings = {}) {
  return {
    itemId,
    categoryId,
    position,
    volume: settings.volume ?? 100,
    accelerator: settings.accelerator ?? null,
    item: { title: item.title ?? itemId, kind: item.kind ?? 'audio', durationSec: item.durationSec ?? null, favorite: Boolean(item.favorite) },
  };
}

// Arrays deliberately out of order: the positions decide.
const BODY = {
  guildId: '111',
  categories: [
    { id: 'c-b', name: 'Bruitages', position: 1, randomAccelerator: null },
    { id: 'c-m', name: 'Mèmes', position: 0, randomAccelerator: 'Ctrl+Alt+M' },
  ],
  entries: [
    entry('s-loose', null, 3, { title: 'Éclat de rire', favorite: true }),
    entry('s-door', 'c-b', 2, { title: 'Porte qui grince', durationSec: 4 }),
    entry('s-boom', 'c-m', 0, { title: 'Vine boom', durationSec: 3, favorite: true }, { volume: 80, accelerator: 'Ctrl+1' }),
    entry('s-orphan', 'c-gone', 4, { title: 'Orphelin', durationSec: 2 }),
    entry('s-bruh', 'c-m', 1, { title: 'Bruh', durationSec: 1 }),
  ],
  limits: { categories: 50 },
};

const board = () => normalizeSoundboard(structuredClone(BODY));
const ids = (list) => list.map((value) => value.itemId);
const shape = (list) => list.map((section) => [section.id, ids(section.entries)]);
const CUSTOM = { search: '', favorites: false, sort: 'custom' };

test('the server answer is read in the member order', () => {
  const soundboard = board();
  assert.equal(soundboard.guildId, '111');
  assert.deepEqual(soundboard.categories.map((category) => category.id), ['c-m', 'c-b']);
  assert.deepEqual(ids(soundboard.entries), ['s-boom', 's-bruh', 's-door', 's-loose', 's-orphan']);
  assert.deepEqual(soundboard.limits, { categories: 50 });
});

test('a sound whose category is gone is shown unsorted', () => {
  const orphan = board().entries.find((value) => value.itemId === 's-orphan');
  assert.equal(orphan.categoryId, null);
});

test('a missing or broken answer is an empty soundboard with the server caps', () => {
  for (const body of [null, undefined, {}, { categories: 'x', entries: 7 }]) {
    const soundboard = normalizeSoundboard(body);
    assert.deepEqual(soundboard.categories, []);
    assert.deepEqual(soundboard.entries, []);
    assert.deepEqual(soundboard.limits, { categories: 50 });
  }
  assert.deepEqual(normalizeSoundboard({ limits: { categories: 2 } }).limits, { categories: 2 });
});

test('only an object answer is read, whatever fields another value carries', () => {
  const callable = Object.assign(() => {}, {
    guildId: '111',
    categories: [{ id: 'c-1', name: 'Un', position: 0 }],
    entries: [entry('a', 'c-1', 0)],
    limits: { categories: 2 },
  });
  for (const body of ['soundboard', 42, true, callable]) {
    const soundboard = normalizeSoundboard(body);
    assert.equal(soundboard.guildId, null, typeof body);
    assert.deepEqual(soundboard.categories, [], typeof body);
    assert.deepEqual(soundboard.entries, [], typeof body);
    assert.deepEqual(soundboard.limits, { categories: 50 }, typeof body);
  }
});

test('a cap that is not a positive whole number falls back to the server cap', () => {
  for (const bad of [0, -1, 2.5, Number.NaN, Number.POSITIVE_INFINITY, 'abc', null]) {
    assert.deepEqual(normalizeSoundboard({ limits: { categories: bad } }).limits, { categories: 50 }, String(bad));
  }
  // 1 is the smallest cap kept.
  assert.deepEqual(normalizeSoundboard({ limits: { categories: 1 } }).limits, { categories: 1 });
  // The soundboard has no cap on its sounds: a stale `entries` cap is not kept.
  assert.deepEqual(normalizeSoundboard({ limits: { entries: 3, categories: 7 } }).limits, { categories: 7 });
});

test('a category without id and a sound without media id are dropped', () => {
  const soundboard = normalizeSoundboard({
    categories: [null, { name: 'Sans id', position: 0 }, 'c-text', { id: 'c-1', name: 'Un', position: 1 }],
    entries: [null, { categoryId: 'c-1', position: 0, volume: 100 }, 7, entry('a', 'c-1', 1)],
  });
  assert.deepEqual(soundboard.categories.map((category) => category.id), ['c-1']);
  assert.deepEqual(ids(soundboard.entries), ['a']);
  assert.deepEqual(shape(sections(soundboard, CUSTOM)), [['c-1', ['a']]]);
});

test('a sound without a title is called « Sans titre »', () => {
  for (const value of [null, undefined, {}, { item: null }, { item: {} }, { item: { title: '' } }]) {
    assert.equal(titleOf(value), 'Sans titre', JSON.stringify(value));
  }
  assert.equal(titleOf(entry('a', null, 0, { title: 'Vine boom' })), 'Vine boom');
});

test('the sections follow the categories, unsorted sounds last', () => {
  assert.deepEqual(shape(sections(board(), CUSTOM)), [
    ['c-m', ['s-boom', 's-bruh']],
    ['c-b', ['s-door']],
    [null, ['s-loose', 's-orphan']],
  ]);
  const [first] = sections(board(), CUSTOM);
  assert.equal(first.category.name, 'Mèmes');
  assert.equal(sections(board(), CUSTOM).at(-1).category, null);
});

test('an empty category stays visible to drop a sound in it, an empty « Sans catégorie » does not', () => {
  const soundboard = normalizeSoundboard({
    categories: [{ id: 'c-x', name: 'Vide', position: 0 }],
    entries: [],
  });
  assert.deepEqual(shape(sections(soundboard, CUSTOM)), [['c-x', []]]);
  assert.deepEqual(sections(normalizeSoundboard({}), CUSTOM), []);
});

test('the search ignores case and accents and hides empty sections', () => {
  assert.deepEqual(shape(sections(board(), { ...CUSTOM, search: 'eclat' })), [[null, ['s-loose']]]);
  assert.deepEqual(shape(sections(board(), { ...CUSTOM, search: '  BRUH ' })), [['c-m', ['s-bruh']]]);
  assert.deepEqual(sections(board(), { ...CUSTOM, search: 'introuvable' }), []);
});

test('the search takes the capital sharp s for the case of ß', () => {
  const soundboard = normalizeSoundboard({
    entries: [entry('gross', null, 0, { title: 'GROẞ' }), entry('street', null, 1, { title: 'Straße' })],
  });
  assert.deepEqual(shape(sections(soundboard, { ...CUSTOM, search: 'groß' })), [[null, ['gross']]]);
  assert.deepEqual(shape(sections(soundboard, { ...CUSTOM, search: 'STRAẞE' })), [[null, ['street']]]);
});

test('the favorites filter keeps the favorite media of the board', () => {
  assert.deepEqual(shape(sections(board(), { ...CUSTOM, favorites: true })), [
    ['c-m', ['s-boom']],
    [null, ['s-loose']],
  ]);
});

test('the sorts apply inside each section', () => {
  assert.deepEqual(shape(sections(board(), { ...CUSTOM, sort: 'title' })), [
    ['c-m', ['s-bruh', 's-boom']],
    ['c-b', ['s-door']],
    [null, ['s-loose', 's-orphan']],
  ]);
  // Shortest first, an unknown length last.
  assert.deepEqual(shape(sections(board(), { ...CUSTOM, sort: 'duration' })), [
    ['c-m', ['s-bruh', 's-boom']],
    ['c-b', ['s-door']],
    [null, ['s-orphan', 's-loose']],
  ]);
  // An unknown sort keeps the member's order.
  assert.deepEqual(shape(sections(board(), { ...CUSTOM, sort: 'nope' })), shape(sections(board(), CUSTOM)));
});

test('the three sorts are offered with distinct French labels', () => {
  assert.deepEqual(Object.keys(SORT_LABELS).sort(), ['custom', 'duration', 'title']);
  for (const [sort, label] of Object.entries(SORT_LABELS)) {
    assert.ok(typeof label === 'string' && label.trim().length > 0, sort);
  }
  assert.equal(new Set(Object.values(SORT_LABELS)).size, 3);
  // Every offered sort other than the member order is one the sections apply.
  for (const sort of Object.keys(SORT_LABELS).filter((key) => key !== 'custom')) {
    assert.notDeepEqual(shape(sections(board(), { ...CUSTOM, sort })), shape(sections(board(), CUSTOM)), sort);
  }
});

test('the title sort reads the numbers in a title as numbers', () => {
  const soundboard = normalizeSoundboard({
    entries: [entry('ten', null, 0, { title: 'Son 10' }), entry('two', null, 1, { title: 'Son 2' }), entry('one', null, 2, { title: 'Son 1' })],
  });
  assert.deepEqual(shape(sections(soundboard, { ...CUSTOM, sort: 'title' })), [[null, ['one', 'two', 'ten']]]);
});

test('the title sort ignores case and accents: such titles keep the member order', () => {
  const soundboard = normalizeSoundboard({
    entries: [
      entry('accent', null, 0, { title: 'Éclat' }),
      entry('plain', null, 1, { title: 'eclat' }),
      entry('upper', null, 2, { title: 'ECLAT' }),
      entry('first', null, 3, { title: 'Applaudissements' }),
    ],
  });
  assert.deepEqual(shape(sections(soundboard, { ...CUSTOM, sort: 'title' })), [[null, ['first', 'accent', 'plain', 'upper']]]);
});

test('dragging is offered only on the member order, unfiltered, with write access', () => {
  assert.equal(canReorder(CUSTOM, 'full'), true);
  assert.equal(canReorder({ ...CUSTOM, search: '   ' }, 'full'), true);
  assert.equal(canReorder({ ...CUSTOM, search: 'b' }, 'full'), false);
  assert.equal(canReorder({ ...CUSTOM, favorites: true }, 'full'), false);
  assert.equal(canReorder({ ...CUSTOM, sort: 'title' }, 'full'), false);
  assert.equal(canReorder(CUSTOM, 'readonly'), false);
  assert.equal(canReorder(CUSTOM, 'unavailable'), false);
});

test('without a chosen sort the member order applies and dragging is offered', () => {
  assert.equal(canReorder({}, 'full'), true);
  assert.equal(canReorder({ search: '', favorites: false }, 'full'), true);
  assert.deepEqual(shape(sections(board(), {})), shape(sections(board(), CUSTOM)));
});

test('the order body names every category and sound once, grouped by category', () => {
  // Positions interleave the categories: the body still groups them.
  const soundboard = normalizeSoundboard({
    categories: [{ id: 'c-1', name: 'Un', position: 0 }, { id: 'c-2', name: 'Deux', position: 1 }],
    entries: [entry('a', 'c-2', 0), entry('b', null, 1), entry('c', 'c-1', 2), entry('d', 'c-2', 3)],
  });
  assert.deepEqual(orderBody(soundboard), { categories: ['c-1', 'c-2'], entries: ['c', 'a', 'd', 'b'] });
  assert.deepEqual(orderBody(board()), {
    categories: ['c-m', 'c-b'],
    entries: ['s-boom', 's-bruh', 's-door', 's-loose', 's-orphan'],
  });
});

test('moving a sound into another category before a given sound', () => {
  const before = board();
  const moved = moveEntry(before, 's-door', { categoryId: 'c-m', beforeItemId: 's-bruh' });
  assert.equal(moved.categoryChanged, true);
  assert.deepEqual(shape(sections(moved.soundboard, CUSTOM)), [
    ['c-m', ['s-boom', 's-door', 's-bruh']],
    ['c-b', []],
    [null, ['s-loose', 's-orphan']],
  ]);
  assert.equal(moved.soundboard.entries.find((value) => value.itemId === 's-door').categoryId, 'c-m');
  // Positions follow the order body: a re-read paints the same order.
  assert.deepEqual(
    moved.soundboard.entries.map((value) => value.position),
    moved.soundboard.entries.map((_, index) => index),
  );
  assert.deepEqual(ids(moved.soundboard.entries), orderBody(moved.soundboard).entries);
  // The input is left untouched.
  assert.deepEqual(before, board());
});

test('moving a sound to the end of a category, or out of every category', () => {
  const end = moveEntry(board(), 's-boom', { categoryId: 'c-m', beforeItemId: null });
  assert.equal(end.categoryChanged, false);
  assert.deepEqual(shape(sections(end.soundboard, CUSTOM))[0], ['c-m', ['s-bruh', 's-boom']]);
  const out = moveEntry(board(), 's-boom', { categoryId: null, beforeItemId: 's-orphan' });
  assert.equal(out.categoryChanged, true);
  assert.deepEqual(shape(sections(out.soundboard, CUSTOM)).at(-1), [null, ['s-loose', 's-boom', 's-orphan']]);
});

test('a move that changes nothing, or names an unknown target, is no move', () => {
  assert.equal(moveEntry(board(), 's-boom', { categoryId: 'c-m', beforeItemId: 's-bruh' }), null);
  assert.equal(moveEntry(board(), 's-bruh', { categoryId: 'c-m', beforeItemId: null }), null);
  assert.equal(moveEntry(board(), 's-boom', { categoryId: 'c-m', beforeItemId: 's-boom' }), null);
  assert.equal(moveEntry(board(), 'nope', { categoryId: 'c-m', beforeItemId: null }), null);
  assert.equal(moveEntry(board(), 's-boom', { categoryId: 'c-gone', beforeItemId: null }), null);
  // The sound to drop before must be in the target category.
  assert.equal(moveEntry(board(), 's-boom', { categoryId: 'c-b', beforeItemId: 's-bruh' }), null);
});

test('a drop that names no category sends the sound to « Sans catégorie »', () => {
  for (const target of [null, undefined, {}]) {
    const moved = moveEntry(board(), 's-boom', target);
    assert.ok(moved, String(target));
    assert.equal(moved.categoryChanged, true);
    assert.deepEqual(shape(sections(moved.soundboard, CUSTOM)).at(-1), [null, ['s-loose', 's-orphan', 's-boom']]);
  }
  const before = moveEntry(board(), 's-boom', { beforeItemId: 's-orphan' });
  assert.deepEqual(shape(sections(before.soundboard, CUSTOM)).at(-1), [null, ['s-loose', 's-boom', 's-orphan']]);
});

test('moving a category', () => {
  const moved = moveCategory(board(), 'c-b', 'c-m');
  assert.deepEqual(orderBody(moved).categories, ['c-b', 'c-m']);
  assert.deepEqual(moved.categories.map((category) => category.position), [0, 1]);
  assert.deepEqual(orderBody(moved).entries, ['s-door', 's-boom', 's-bruh', 's-loose', 's-orphan']);
  assert.deepEqual(orderBody(moveCategory(board(), 'c-m', null)).categories, ['c-b', 'c-m']);
  assert.equal(moveCategory(board(), 'c-m', 'c-b'), null);
  assert.equal(moveCategory(board(), 'c-b', null), null);
  assert.equal(moveCategory(board(), 'c-m', 'c-m'), null);
  assert.equal(moveCategory(board(), 'nope', null), null);
  assert.equal(moveCategory(board(), 'c-m', 'nope'), null);
});

test('moving a category among three lands exactly before its target', () => {
  const three = () =>
    normalizeSoundboard({
      categories: [
        { id: 'c-1', name: 'Un', position: 0 },
        { id: 'c-2', name: 'Deux', position: 1 },
        { id: 'c-3', name: 'Trois', position: 2 },
      ],
      entries: [entry('a', 'c-1', 0), entry('b', 'c-2', 1), entry('c', 'c-3', 2)],
    });
  const moved = moveCategory(three(), 'c-3', 'c-2');
  assert.deepEqual(orderBody(moved), { categories: ['c-1', 'c-3', 'c-2'], entries: ['a', 'c', 'b'] });
  assert.deepEqual(moved.categories.map((category) => category.position), [0, 1, 2]);
  assert.deepEqual(orderBody(moveCategory(three(), 'c-1', 'c-3')).categories, ['c-2', 'c-1', 'c-3']);
  // An unknown target is no move, wherever the category stands.
  for (const id of ['c-1', 'c-2', 'c-3']) {
    assert.equal(moveCategory(three(), id, 'nope'), null, id);
  }
});

test('the keyboard moves a sound one place inside its section', () => {
  assert.deepEqual(stepEntry(board(), 's-bruh', -1), { categoryId: 'c-m', beforeItemId: 's-boom' });
  assert.deepEqual(stepEntry(board(), 's-boom', 1), { categoryId: 'c-m', beforeItemId: null });
  assert.deepEqual(stepEntry(board(), 's-loose', 1), { categoryId: null, beforeItemId: null });
  assert.equal(stepEntry(board(), 's-boom', -1), null);
  assert.equal(stepEntry(board(), 's-bruh', 1), null);
  assert.equal(stepEntry(board(), 'nope', 1), null);
  // Applied, a step is a real move.
  const down = moveEntry(board(), 's-boom', stepEntry(board(), 's-boom', 1));
  assert.deepEqual(shape(sections(down.soundboard, CUSTOM))[0], ['c-m', ['s-bruh', 's-boom']]);
});

test('the keyboard moves a category one place', () => {
  assert.deepEqual(stepCategory(board(), 'c-b', -1), { beforeCategoryId: 'c-m' });
  assert.deepEqual(stepCategory(board(), 'c-m', 1), { beforeCategoryId: null });
  assert.equal(stepCategory(board(), 'c-m', -1), null);
  assert.equal(stepCategory(board(), 'c-b', 1), null);
  assert.equal(stepCategory(board(), 'nope', 1), null);
});

test('an entry body keeps every setting it does not change', () => {
  const boom = board().entries[0];
  assert.deepEqual(entryBody(boom), { categoryId: 'c-m', volume: 80, accelerator: 'Ctrl+1' });
  assert.deepEqual(entryBody(boom, { categoryId: null }), { categoryId: null, volume: 80, accelerator: 'Ctrl+1' });
  assert.deepEqual(entryBody(boom, { volume: 120 }), { categoryId: 'c-m', volume: 120, accelerator: 'Ctrl+1' });
  assert.deepEqual(entryBody(boom, { accelerator: null }), { categoryId: 'c-m', volume: 80, accelerator: null });
  assert.deepEqual(entryBody(boom, { volume: undefined, accelerator: undefined }), entryBody(boom));
  assert.equal(entryBody(boom, { volume: 250 }).volume, 200);
});

test('a volume is a whole percent between 0 and 200', () => {
  assert.equal(VOLUME_DEFAULT, 100);
  assert.equal(clampVolume(0), 0);
  assert.equal(clampVolume(200), 200);
  assert.equal(clampVolume(-5), 0);
  assert.equal(clampVolume(250), 200);
  assert.equal(clampVolume(99.6), 100);
  assert.equal(clampVolume('140'), 140);
  assert.equal(clampVolume('abc'), 100);
  assert.equal(clampVolume(null), 100);
  // An emptied field is not a mute: it reads as the default volume.
  assert.equal(clampVolume(''), 100);
  assert.equal(formatVolume(150), '150 %');
});

test('who may use the tab', () => {
  assert.equal(accessOf({ role: 'member' }), 'full');
  assert.equal(accessOf({ role: 'admin', sessionMode: 'normal' }), 'full');
  assert.equal(accessOf({ role: 'guest' }), 'unavailable');
  assert.equal(accessOf({ role: 'member', guestMode: true }), 'readonly');
  assert.equal(accessOf({ role: 'admin', sessionMode: 'invite_read_only' }), 'readonly');
  assert.equal(accessOf({ role: 'member', readOnlyRefused: true }), 'readonly');
  assert.equal(accessOf({ role: 'member', errorCode: 'member_required' }), 'unavailable');
  assert.equal(accessOf({ role: 'member', errorCode: 'forbidden' }), 'unavailable');
  // A guest stays out even with a read-only session.
  assert.equal(accessOf({ role: 'guest', guestMode: true }), 'unavailable');
  assert.equal(accessOf({ role: 'member', errorCode: 'timeout' }), 'full');
  assert.equal(accessOf(), 'full');
});

test('the unavailable tab says why', () => {
  assert.match(unavailableMessage('forbidden'), /board/);
  assert.match(unavailableMessage('member_required'), /membre/);
  assert.equal(unavailableMessage(undefined), unavailableMessage('member_required'));
});

test('a role that cannot view the board is told so, not that it is no member', () => {
  assert.equal(unavailableMessage('forbidden'), ERROR_MESSAGES.forbidden);
  assert.match(unavailableMessage('forbidden'), /rôle/);
  assert.notEqual(unavailableMessage('forbidden'), unavailableMessage('member_required'));
  assert.equal(unavailableMessage(''), ERROR_MESSAGES.member_required);
});

test('every error of the soundboard API reads in French', () => {
  const codes = [
    'unauthorized',
    'read_only_session',
    'member_required',
    'forbidden',
    'item_not_found',
    'category_not_found',
    'invalid_payload',
    'not_audible',
    'accelerator_taken',
    'category_name_taken',
    'order_mismatch',
    'soundboard_categories_full',
  ];
  for (const code of codes) {
    const message = errorMessage({ code, message: 'repli' });
    assert.equal(message, ERROR_MESSAGES[code], code);
    assert.ok(message.length > 20 && !message.includes(code), `${code}: ${message}`);
  }
  assert.match(ERROR_MESSAGES.not_audible, /son/);
  assert.equal(ERROR_MESSAGES.soundboard_full, undefined, 'a soundboard has no cap on its sounds');
  assert.match(ERROR_MESSAGES.soundboard_categories_full, /50/);
});

test('an unknown error keeps the message of the request, then a fallback', () => {
  assert.equal(errorMessage({ code: 'nope', message: 'Le serveur met trop de temps à répondre.' }), 'Le serveur met trop de temps à répondre.');
  assert.equal(errorMessage('Texte brut'), 'Texte brut');
  assert.equal(errorMessage({}), 'Action impossible.');
  assert.equal(errorMessage(null), 'Action impossible.');
});

test('the engine refusals read in French', () => {
  assert.equal(commandErrorCode('not_cached'), 'not_cached');
  assert.equal(commandErrorCode(new Error('no_engine')), 'no_engine');
  assert.equal(commandErrorCode({ code: 'unknown_item', message: 'x' }), 'unknown_item');
  assert.equal(commandErrorCode({ message: 'brut' }), 'brut');
  assert.equal(commandErrorCode(null), null);
  assert.match(playErrorMessage('not_cached'), /encore en préparation sur le serveur/);
  assert.match(playErrorMessage('unknown_item'), /pas encore synchronisé/);
  assert.match(playErrorMessage('no_engine'), /moteur audio/);
  assert.equal(playErrorMessage('autre'), 'Lecture impossible.');
});

// The engine answers `not_cached` and `unknown_item` for one sound and for a
// pick among several (random, next, previous) alike: the message says what
// went wrong with what was asked.
test('an engine refusal reads for what was asked', () => {
  // One sound whose file is missing or unreadable will not become playable.
  assert.match(playErrorMessage('not_cached', { failed: true }), /son fichier est absent ou illisible par l’overlay/);
  assert.doesNotMatch(playErrorMessage('not_cached', { failed: true }), /réessaie/);
  // One whose import failed on the server will never be ready anywhere.
  const importFailed = playErrorMessage('not_cached', { failed: true, importFailed: true });
  assert.match(importFailed, /^L’import de ce média n’a pas abouti/);
  assert.doesNotMatch(importFailed, /réessaie|téléchargé|cet appareil/);
  // The engine's copy that lacks the sound says so, whatever its file here
  // or its import.
  assert.match(playErrorMessage('unknown_item', { failed: true }), /pas encore synchronisé/);
  assert.match(playErrorMessage('unknown_item', { failed: true, importFailed: true }), /pas encore synchronisé/);
  assert.equal(playErrorMessage('autre', { failed: true }), 'Lecture impossible.');
  assert.equal(playErrorMessage('autre', { failed: true, importFailed: true }), 'Lecture impossible.');
  // A pick: nothing to pick from, or nothing ready (prepared on the server,
  // or unavailable).
  assert.match(playErrorMessage('unknown_item', { pick: true, empty: true }), /aucun son/i);
  assert.match(playErrorMessage('unknown_item', { pick: true, empty: true, category: true }), /Cette catégorie n’a aucun son/);
  assert.match(playErrorMessage('unknown_item', { pick: true }), /pas encore synchronisés/);
  assert.match(playErrorMessage('not_cached', { pick: true }), /^Aucun son n’est prêt : ils sont en préparation sur le serveur/);
  assert.match(playErrorMessage('not_cached', { pick: true, category: true }), /Aucun son de cette catégorie n’est prêt/);
  // The engine that cannot start reads the same whatever was asked.
  assert.equal(playErrorMessage('no_engine', { pick: true, category: true }), playErrorMessage('no_engine'));
  assert.equal(playErrorMessage('autre', { pick: true }), 'Lecture impossible.');
});

// Nothing of a sound is kept on this device: it is fetched while it plays, so
// `not_cached` means the sound is not ready (the server still converts it, or
// it failed). Whatever was asked, the refusal never speaks of a download or a
// copy on this device; the one of a pending sound says the server prepares it
// and is worth a retry.
test('a not_cached refusal says the server prepares the sound, never a download here', () => {
  const contexts = [{}, { failed: true }, { failed: true, importFailed: true }, { pick: true }, { pick: true, category: true }];
  for (const context of contexts) {
    const message = playErrorMessage('not_cached', context);
    assert.doesNotMatch(message, /télécharg|cache|sur cet appareil|\bici\b/i, `${JSON.stringify(context)}: ${message}`);
  }
  assert.match(playErrorMessage('not_cached'), /^Ce son est encore en préparation sur le serveur : réessaie/);
  for (const context of [{ pick: true }, { pick: true, category: true }]) {
    assert.match(playErrorMessage('not_cached', context), /n’est prêt : ils sont en préparation sur le serveur ou indisponibles\.$/, JSON.stringify(context));
  }
  // A failed sound will not become ready: no retry is offered.
  assert.doesNotMatch(playErrorMessage('not_cached', { failed: true }), /préparation|réessaie/);
});

test('a refusal code is read without the spaces around it', () => {
  assert.equal(commandErrorCode('  not_cached\n'), 'not_cached');
  assert.equal(commandErrorCode(new Error(' no_engine ')), 'no_engine');
  assert.match(playErrorMessage(commandErrorCode(' unknown_item ')), /pas encore synchronisé/);
});

test('a refusal without a readable code has none', () => {
  for (const error of [undefined, {}, { message: 42 }, { code: 7 }, 42]) {
    assert.equal(commandErrorCode(error), null, JSON.stringify(error));
  }
});

test('the shortcut check names what already uses the shortcut', () => {
  assert.equal(checkRefusal({ ok: true }), null);
  const refusal = checkRefusal({ ok: false, conflict: { source: 'media_binding', label: 'Bruh' } });
  assert.match(refusal, /Bruh/);
  assert.ok(refusal.includes(SOURCE_LABELS.media_binding));
  for (const source of ['manual_reload', 'shortcut', 'soundboard_local', 'media_binding', 'soundboard_sound', 'soundboard_category']) {
    assert.ok(SOURCE_LABELS[source], source);
    assert.ok(checkRefusal({ ok: false, conflict: { source, label: 'X' } }).includes(SOURCE_LABELS[source]), source);
  }
  // An unknown source or a missing label still refuses with a sentence.
  assert.match(checkRefusal({ ok: false, conflict: { source: 'nouveau' } }), /déjà pris/);
  // Without a usable answer the shortcut is refused, never sent unchecked.
  for (const answer of [null, undefined, 'ok', {}, { ok: false }]) {
    assert.match(checkRefusal(answer), /raccourci/);
  }
});

test('a shortcut taken by an unknown part of LiveChat is still named', () => {
  for (const conflict of [{ source: 'nouveau', label: 'X' }, { source: 'nouveau' }, {}]) {
    const refusal = checkRefusal({ ok: false, conflict });
    assert.match(refusal, /LiveChat/, JSON.stringify(conflict));
    assert.ok(!refusal.includes('()'), refusal);
  }
});

test('lost shortcuts are those of the soundboard, with their reason', () => {
  const conflicts = [
    { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'conflict', winner: 'Rechargement manuel' },
    { accelerator: 'Ctrl+Alt+M', source: 'soundboard_category', categoryId: 'c-m', reason: 'os_refused' },
    { accelerator: 'F9', source: 'media_binding', itemId: 'v-1', reason: 'conflict' },
  ];
  assert.deepEqual(lostShortcuts(conflicts).map((value) => value.accelerator), ['Ctrl+1', 'Ctrl+Alt+M']);
  assert.deepEqual(lostShortcuts('x'), []);
  assert.equal(conflictFor(conflicts, { itemId: 's-boom' }).accelerator, 'Ctrl+1');
  assert.equal(conflictFor(conflicts, { categoryId: 'c-m' }).accelerator, 'Ctrl+Alt+M');
  // A board shortcut of the same media is not a soundboard one.
  assert.equal(conflictFor(conflicts, { itemId: 'v-1' }), null);
  assert.equal(conflictFor(conflicts, { itemId: 's-bruh' }), null);
  assert.equal(conflictFor(null, { itemId: 's-boom' }), null);
  assert.match(lostReason(conflicts[0]), /Rechargement manuel/);
  assert.match(lostReason(conflicts[1]), /Windows/);
  assert.match(lostReason({ reason: 'conflict' }), /LiveChat/);
});

test('a lost shortcut belongs to its own kind of target, whatever ids its payload carries', () => {
  // A sound's payload may also name its category, a category's may carry an
  // item: the source decides.
  const conflicts = [
    { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', categoryId: 'c-m', reason: 'conflict' },
    { accelerator: 'Ctrl+Alt+B', source: 'soundboard_category', categoryId: 'c-b', itemId: 's-door', reason: 'os_refused' },
  ];
  assert.equal(conflictFor(conflicts, { categoryId: 'c-m' }), null);
  assert.equal(conflictFor(conflicts, { itemId: 's-door' }), null);
  assert.equal(conflictFor(conflicts, { categoryId: 'c-b' }).accelerator, 'Ctrl+Alt+B');
  assert.equal(conflictFor(conflicts, { itemId: 's-boom' }).accelerator, 'Ctrl+1');
  // Another category's lost shortcut is not this one's.
  assert.equal(conflictFor(conflicts, { categoryId: 'c-other' }), null);
});

test('the playback of one sound', () => {
  const playback = {
    playing: [
      { itemId: 's-boom', positionMs: 500, durationMs: 3000, paused: false },
      { itemId: 's-boom', positionMs: 1500, durationMs: 3000, paused: true },
      { itemId: 's-door', positionMs: 5000, durationMs: 4000, paused: false },
      { itemId: 's-bruh', positionMs: 10, durationMs: 0, paused: false },
    ],
    mode: 'overlap',
  };
  // The newest copy of a sound wins.
  assert.deepEqual(playingOf(playback, 's-boom'), { positionMs: 1500, durationMs: 3000, paused: true, progress: 0.5 });
  assert.equal(playingOf(playback, 's-door').progress, 1);
  assert.equal(playingOf(playback, 's-bruh').progress, 0);
  assert.equal(playingOf(playback, 's-loose'), null);
  assert.equal(playingOf(null, 's-boom'), null);
  assert.equal(playingOf({ playing: 'x' }, 's-boom'), null);
});

test('a playing entry without a sound id is ignored', () => {
  const playback = {
    playing: [
      null,
      { itemId: 'a', positionMs: 50, durationMs: 100, paused: false },
      { positionMs: 10, durationMs: 100, paused: true },
      'x',
    ],
    mode: 'cut',
  };
  assert.deepEqual(playingOf(playback, 'a'), { positionMs: 50, durationMs: 100, paused: false, progress: 0.5 });
  const transport = transportState(playback);
  assert.equal(transport.count, 1);
  assert.equal(transport.current.itemId, 'a');
  assert.equal(transport.paused, false);
});

test('the transport shows the newest sound and the mode', () => {
  assert.deepEqual(transportState({ playing: [], mode: 'cut' }), { active: false, paused: false, count: 0, current: null, mode: 'cut' });
  assert.deepEqual(transportState(null), { active: false, paused: false, count: 0, current: null, mode: 'cut' });
  const two = transportState({
    playing: [
      { itemId: 'a', positionMs: 0, durationMs: 1000, paused: true },
      { itemId: 'b', positionMs: 250, durationMs: 1000, paused: false },
    ],
    mode: 'overlap',
  });
  assert.equal(two.active, true);
  assert.equal(two.count, 2);
  assert.equal(two.current.itemId, 'b');
  assert.equal(two.current.progress, 0.25);
  assert.equal(two.paused, false);
  assert.equal(two.mode, 'overlap');
  const paused = transportState({ playing: [{ itemId: 'a', positionMs: 0, durationMs: 1000, paused: true }], mode: 'bizarre' });
  assert.equal(paused.paused, true);
  assert.equal(paused.mode, 'cut');
});

test('the cache state of the sounds', () => {
  const cache = { items: { 's-boom': 'ready', 's-bruh': 'pending', 's-door': 'failed', 's-loose': 'pending', other: 'failed', bad: 'gone' } };
  assert.equal(cacheStateOf(cache, 's-boom'), 'ready');
  assert.equal(cacheStateOf(cache, 's-bruh'), 'pending');
  assert.equal(cacheStateOf(cache, 's-door'), 'failed');
  assert.equal(cacheStateOf(cache, 'bad'), null);
  assert.equal(cacheStateOf(cache, 'unknown'), null);
  assert.equal(cacheStateOf(null, 's-boom'), null);
  // Only the sounds of this soundboard count.
  assert.deepEqual(cacheSummary(cache, board().entries), { pending: 2, failed: 1, importFailed: 0 });
  assert.deepEqual(cacheSummary(null, board().entries), { pending: 0, failed: 0, importFailed: 0 });
});

// A media whose import failed on the server will never be ready, on any
// device: it is not counted as a file the overlay cannot play.
test('a failed import is counted apart from a file the overlay cannot play', () => {
  const soundboard = board();
  soundboard.entries.find((entry) => entry.itemId === 's-door').item.failed = true;
  soundboard.entries.find((entry) => entry.itemId === 's-boom').item.failed = true;
  // The shell still says s-boom is ready: its pad says nothing.
  const cache = { items: { 's-boom': 'ready', 's-bruh': 'failed', 's-door': 'failed', 's-loose': 'pending' } };
  assert.deepEqual(cacheSummary(cache, soundboard.entries), { pending: 1, failed: 1, importFailed: 1 });
  // Each pad says the same as the status line.
  const states = Object.fromEntries(soundboard.entries.map((entry) => [entry.itemId, padCacheState(cache, entry)]));
  assert.deepEqual(states, { 's-boom': null, 's-bruh': 'failed', 's-door': 'importFailed', 's-loose': 'pending', 's-orphan': null });
  // No entry, or no cache yet: nothing to say.
  assert.equal(padCacheState(cache, null), null);
  assert.equal(padCacheState(null, soundboard.entries[0]), null);
});

// A play asked for a sound the soundboard no longer lists (its cache state
// outlived it) has no entry: it is not a failed import, and does not throw.
test('only a sound the server could not import is read as a failed import', () => {
  assert.equal(importFailedEntry({ itemId: 'a', item: { failed: true } }), true);
  const others = [undefined, null, {}, { itemId: 'a' }, { item: null }, { item: { failed: false } }, { item: { failed: 'true' } }];
  for (const entry of others) {
    assert.equal(importFailedEntry(entry), false, JSON.stringify(entry));
  }
});

test('without a list of sounds no cache state is counted', () => {
  // A shell that reports every media as still prepared by the server.
  const everythingPending = { items: new Proxy({}, { get: () => 'pending' }) };
  assert.deepEqual(cacheSummary(everythingPending, [{ itemId: 'a' }]), { pending: 1, failed: 0, importFailed: 0 });
  for (const entries of [null, undefined, 'abc', { itemId: 'a' }]) {
    assert.deepEqual(cacheSummary(everythingPending, entries), { pending: 0, failed: 0, importFailed: 0 }, String(entries));
  }
});

test('a category name is 1 to 64 characters, trimmed, without control characters', () => {
  assert.deepEqual(validCategoryName('  Bruitages  '), { ok: true, name: 'Bruitages' });
  assert.deepEqual(validCategoryName('é'.repeat(64)), { ok: true, name: 'é'.repeat(64) });
  // Counted in characters, like the server: an emoji is one.
  assert.equal(validCategoryName('🔊'.repeat(64)).ok, true);
  for (const name of ['', '   ', 'x'.repeat(65), 'a\u0007b', null, 42]) {
    const result = validCategoryName(name);
    assert.equal(result.ok, false, String(name));
    assert.ok(result.message.length > 10);
  }
});
