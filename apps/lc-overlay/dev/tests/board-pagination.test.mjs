// Board pagination: the guild board must show every item, not only the first
// page. These tests pin the walk over `total` (including rows the server skips
// when an asset is missing) and the deduplication of a shifting window.
//
// A regression to a single `limit=200` request hides the oldest board items
// behind an invisible cutoff; the last test reads `data.js` to pin the call
// site to the walk.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { BOARD_PAGE_SIZE, fetchAllBoardItems } from '../../web/app/core/board-pagination.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');

function board(total, pageOf) {
  const calls = [];
  const fetchPage = async ({ limit, offset }) => {
    calls.push({ limit, offset });
    const items = pageOf(offset, limit);
    return {
      total,
      limit,
      offset,
      // A short page can still be followed by another page: the server skips
      // rows whose asset is missing but `total` counts every row.
      items,
    };
  };
  return { fetchPage, calls };
}

const itemsRange = (start, count) =>
  Array.from({ length: count }, (_, index) => ({ id: `item-${start + index}` }));

test('walks every page until total, including a short page followed by more rows', async () => {
  const pages = [itemsRange(0, 200), itemsRange(1000, 150), itemsRange(2000, 100)];
  const walk = board(450, (offset) => {
    const index = offset / 200;
    return pages[index] || [];
  });

  const items = await fetchAllBoardItems(walk.fetchPage);

  assert.equal(items.length, 450);
  assert.deepEqual(
    walk.calls.map((call) => call.offset),
    [0, 200, 400],
  );
  assert.deepEqual(
    walk.calls.map((call) => call.limit),
    [BOARD_PAGE_SIZE, BOARD_PAGE_SIZE, BOARD_PAGE_SIZE],
  );
  assert.equal(items[0].id, 'item-0');
  assert.equal(items.at(-1).id, 'item-2099');
});

test('stops at total instead of asking for one page too many', async () => {
  const walk = board(400, (offset, limit) => itemsRange(offset, limit));

  const items = await fetchAllBoardItems(walk.fetchPage);

  assert.equal(items.length, 400);
  assert.equal(walk.calls.length, 2);
  assert.deepEqual(
    walk.calls.map((call) => call.offset),
    [0, 200],
  );
});

test('deduplicates items repeated by a board change between pages', async () => {
  const first = itemsRange(0, 200);
  const second = [{ id: 'item-199' }, ...itemsRange(199, 51)];
  const walk = board(250, (offset) => (offset === 0 ? first : second));

  const items = await fetchAllBoardItems(walk.fetchPage);

  assert.equal(items.length, 250);
  assert.equal(items.filter((item) => item.id === 'item-199').length, 1);
  assert.equal(items.at(-1).id, 'item-249');
});

test('an empty board resolves without looping', async () => {
  const walk = board(0, () => []);

  const items = await fetchAllBoardItems(walk.fetchPage);

  assert.deepEqual(items, []);
  assert.equal(walk.calls.length, 1);
});

test('a payload without total stops on the short last page', async () => {
  const calls = [];
  const fetchPage = async ({ limit, offset }) => {
    calls.push({ limit, offset });
    return { items: offset === 0 ? itemsRange(0, limit) : itemsRange(limit, 7) };
  };

  const items = await fetchAllBoardItems(fetchPage);

  assert.equal(items.length, 207);
  assert.equal(calls.length, 2);
});

test('a fetched page error rejects instead of returning a partial board', async () => {
  const fetchPage = async ({ offset }) => {
    if (offset > 0) {
      throw new Error('network down');
    }
    return { total: 400, limit: 200, offset: 0, items: itemsRange(0, 200) };
  };

  await assert.rejects(() => fetchAllBoardItems(fetchPage), /network down/);
});

test('an inconsistent total stops on an empty page', async () => {
  const calls = [];
  const fetchPage = async ({ offset, limit }) => {
    calls.push(offset);
    return {
      total: 10_000,
      limit,
      offset,
      items: offset === 0 ? itemsRange(0, limit) : [],
    };
  };

  const items = await fetchAllBoardItems(fetchPage);

  assert.equal(items.length, 200);
  assert.equal(calls.length, 2);
});

test('the guild board loads through the walk, never a single fixed page', () => {
  const data = read('data.js');
  assert.match(data, /import \{ fetchAllBoardItems \} from '\.\/core\/board-pagination\.js';/);
  assert.match(data, /fetchAllBoardItems\(/);
  assert.match(data, /media-board\/items\?limit=\$\{limit\}&offset=\$\{offset\}/);
  assert.doesNotMatch(data, /media-board\/items\?limit=200/);
});
