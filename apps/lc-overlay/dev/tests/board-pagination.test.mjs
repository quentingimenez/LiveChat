// Board pagination: the board is served page by page with an opaque cursor.
// The client walks every page (48 items first, then 200) so it can paint the
// first cards early, and it must never loop forever on a broken nextCursor.
// These tests pin the walk contract, the single-item changes applied on top of
// a loaded board, and the path encoding of the cursor.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  BOARD_FIRST_PAGE_SIZE,
  BOARD_PAGE_SIZE,
  boardItemsPath,
  fetchBoardItems,
  removeBoardItem,
  upsertBoardItem,
} from '../../web/app/core/board-pagination.js';

const itemsRange = (start, count) =>
  Array.from({ length: count }, (_, index) => ({
    id: `item-${start + index}`,
    createdAt: new Date(Date.UTC(2024, 0, 1) - (start + index) * 1000).toISOString(),
  }));

function walkOver(pages) {
  const calls = [];
  const fetchPage = async ({ limit, cursor }) => {
    calls.push({ limit, cursor });
    const page = pages.get(cursor);
    assert.ok(page, `unexpected cursor ${cursor}`);
    return page;
  };
  return { calls, fetchPage };
}

test('walks 48 items first, then 200, until nextCursor is null', async () => {
  const pages = new Map([
    [null, { items: itemsRange(0, BOARD_FIRST_PAGE_SIZE), nextCursor: 'next-1', total: 248, limit: BOARD_FIRST_PAGE_SIZE }],
    ['next-1', { items: itemsRange(BOARD_FIRST_PAGE_SIZE, BOARD_PAGE_SIZE), nextCursor: null, total: null, limit: BOARD_PAGE_SIZE }],
  ]);
  const walk = walkOver(pages);

  const { items, total } = await fetchBoardItems(walk.fetchPage);

  assert.equal(items.length, 248);
  // Only the first page carries the total: a later page cannot replace it.
  assert.equal(total, 248);
  assert.deepEqual(walk.calls, [
    { limit: BOARD_FIRST_PAGE_SIZE, cursor: null },
    { limit: BOARD_PAGE_SIZE, cursor: 'next-1' },
  ]);
  assert.equal(items[0].id, 'item-0');
  assert.equal(items.at(-1).id, 'item-247');
});

test('paints the first page through onFirstPage when the walk continues', async () => {
  const first = itemsRange(0, BOARD_FIRST_PAGE_SIZE);
  const pages = new Map([
    [null, { items: first, nextCursor: 'next-1', total: 248, limit: BOARD_FIRST_PAGE_SIZE }],
    ['next-1', { items: itemsRange(BOARD_FIRST_PAGE_SIZE, BOARD_PAGE_SIZE), nextCursor: null, total: 9999, limit: BOARD_PAGE_SIZE }],
  ]);
  const walk = walkOver(pages);
  const seen = [];
  const { items, total } = await fetchBoardItems(walk.fetchPage, {
    onFirstPage: (page) => {
      seen.push({
        ids: page.items.map((item) => item.id),
        total: page.total,
        complete: page.complete,
      });
      // The callback receives a copy: mutating it cannot corrupt the walk.
      page.items.push({ id: 'injected' });
    },
  });

  assert.equal(seen.length, 1);
  assert.deepEqual(seen[0].ids, first.map((item) => item.id));
  assert.equal(seen[0].total, 248);
  assert.equal(seen[0].complete, false);
  assert.equal(total, 248);
  assert.equal(items.length, 248);
  assert.equal(items.some((item) => item.id === 'injected'), false);
});

test('onFirstPage receives complete=true for a one-page board', async () => {
  const pages = new Map([
    [null, { items: itemsRange(0, 3), nextCursor: null, total: 3, limit: BOARD_FIRST_PAGE_SIZE }],
  ]);
  const walk = walkOver(pages);
  const seen = [];

  const { items } = await fetchBoardItems(walk.fetchPage, {
    onFirstPage: (page) => seen.push(page),
  });

  assert.equal(seen.length, 1);
  assert.deepEqual(seen[0].items.map((item) => item.id), ['item-0', 'item-1', 'item-2']);
  assert.equal(seen[0].total, 3);
  assert.equal(seen[0].complete, true);
  assert.deepEqual(items.map((item) => item.id), ['item-0', 'item-1', 'item-2']);
  assert.equal(walk.calls.length, 1);
});

test('deduplicates repeated ids (keeping the first) and skips falsy items', async () => {
  const first = itemsRange(0, 3);
  const pages = new Map([
    [null, { items: [null, ...first, undefined], nextCursor: 'next-1', total: 5, limit: BOARD_FIRST_PAGE_SIZE }],
    ['next-1', { items: [{ id: 'item-0' }, ...itemsRange(3, 2)], nextCursor: null, total: null, limit: BOARD_PAGE_SIZE }],
  ]);
  const walk = walkOver(pages);

  const { items } = await fetchBoardItems(walk.fetchPage);

  assert.deepEqual(items.map((item) => item.id), ['item-0', 'item-1', 'item-2', 'item-3', 'item-4']);
  // The first occurrence wins, not the later copy.
  assert.equal(items[0], first[0]);
});

test('an empty board resolves from its first page', async () => {
  const pages = new Map([
    [null, { items: [], nextCursor: null, total: 0, limit: BOARD_FIRST_PAGE_SIZE }],
  ]);
  const walk = walkOver(pages);

  const { items, total } = await fetchBoardItems(walk.fetchPage);

  assert.deepEqual(items, []);
  assert.equal(total, 0);
  assert.equal(walk.calls.length, 1);
});

test('a rejected fetchPage rejects the whole walk', async () => {
  const fetchPage = async ({ cursor }) => {
    if (cursor) {
      throw new Error('network down');
    }
    return { items: itemsRange(0, 48), nextCursor: 'next-1', total: 400, limit: 48 };
  };

  await assert.rejects(() => fetchBoardItems(fetchPage), /network down/);
});

test('a repeated nextCursor throws pagination_loop instead of looping', async () => {
  const calls = [];
  const fetchPage = async ({ cursor }) => {
    calls.push(cursor);
    return { items: [], nextCursor: 'same-cursor', total: 10, limit: 48 };
  };

  await assert.rejects(
    () => fetchBoardItems(fetchPage),
    (error) => error.code === 'pagination_loop',
  );
  assert.equal(calls.length, 2);
});

test('stops after 10000 pages with pagination_loop', async () => {
  let calls = 0;
  const fetchPage = async () => {
    calls += 1;
    return { items: [], nextCursor: `cursor-${calls}`, total: null, limit: 48 };
  };

  await assert.rejects(
    () => fetchBoardItems(fetchPage),
    (error) => error.code === 'pagination_loop',
  );
  assert.equal(calls, 10000);
});

test('boardItemsPath encodes the cursor and omits an empty one', () => {
  assert.equal(boardItemsPath({ limit: 48 }), '/overlay/media-board/items?limit=48');
  assert.equal(boardItemsPath({ limit: 200, cursor: null }), '/overlay/media-board/items?limit=200');
  assert.equal(boardItemsPath({ limit: 200, cursor: '' }), '/overlay/media-board/items?limit=200');
  assert.equal(
    boardItemsPath({ limit: 200, cursor: 'a+/=&b' }),
    '/overlay/media-board/items?limit=200&cursor=a%2B%2F%3D%26b',
  );
});

test('upsertBoardItem replaces a matching id in place on a new array', () => {
  const first = { id: 'first', createdAt: '2024-01-03T00:00:00Z' };
  const second = { id: 'second', createdAt: '2024-01-02T00:00:00Z' };
  const third = { id: 'third', createdAt: '2024-01-01T00:00:00Z' };
  const items = [first, second, third];
  const replacement = { id: 'second', createdAt: '2024-01-02T00:00:00Z', title: 'new title' };

  const next = upsertBoardItem(items, replacement);

  assert.notEqual(next, items);
  assert.deepEqual(next.map((item) => item.id), ['first', 'second', 'third']);
  assert.equal(next[1], replacement);
  assert.equal(items[1], second);
});

test('upsertBoardItem keeps the createdAt-desc then id-asc order', () => {
  const items = [
    { id: 'b', createdAt: '2024-01-03T00:00:00Z' },
    { id: 'd', createdAt: '2024-01-01T00:00:00Z' },
  ];

  assert.deepEqual(
    upsertBoardItem(items, { id: 'a', createdAt: '2024-01-04T00:00:00Z' }).map((item) => item.id),
    ['a', 'b', 'd'],
  );
  assert.deepEqual(
    upsertBoardItem(items, { id: 'c', createdAt: '2024-01-02T00:00:00Z' }).map((item) => item.id),
    ['b', 'c', 'd'],
  );
  assert.deepEqual(
    upsertBoardItem(items, { id: 'e', createdAt: '2023-12-31T00:00:00Z' }).map((item) => item.id),
    ['b', 'd', 'e'],
  );
  assert.deepEqual(items.map((item) => item.id), ['b', 'd']);
});

test('upsertBoardItem breaks equal createdAt by ascending id', () => {
  const items = [
    { id: 'b', createdAt: '2024-01-02T00:00:00Z' },
    { id: 'd', createdAt: '2024-01-02T00:00:00Z' },
  ];

  assert.deepEqual(
    upsertBoardItem(items, { id: 'a', createdAt: '2024-01-02T00:00:00Z' }).map((item) => item.id),
    ['a', 'b', 'd'],
  );
  assert.deepEqual(
    upsertBoardItem(items, { id: 'c', createdAt: '2024-01-02T00:00:00Z' }).map((item) => item.id),
    ['b', 'c', 'd'],
  );
  assert.deepEqual(
    upsertBoardItem(items, { id: 'e', createdAt: '2024-01-02T00:00:00Z' }).map((item) => item.id),
    ['b', 'd', 'e'],
  );
});

test('upsertBoardItem puts an unparseable createdAt first', () => {
  const items = [{ id: 'b', createdAt: '2024-01-01T00:00:00Z' }];

  assert.deepEqual(
    upsertBoardItem(items, { id: 'x', createdAt: 'not-a-date' }).map((item) => item.id),
    ['x', 'b'],
  );
  assert.deepEqual(
    upsertBoardItem(items, { id: 'x' }).map((item) => item.id),
    ['x', 'b'],
  );
});

test('removeBoardItem returns a new array without the id', () => {
  const items = [{ id: 'a' }, { id: 'b' }];

  const next = removeBoardItem(items, 'a');
  assert.notEqual(next, items);
  assert.deepEqual(next.map((item) => item.id), ['b']);
  assert.deepEqual(items.map((item) => item.id), ['a', 'b']);

  const absent = removeBoardItem(items, 'missing');
  assert.notEqual(absent, items);
  assert.deepEqual(absent.map((item) => item.id), ['a', 'b']);
});

test('a malformed page is read defensively: no items, no total, empty cursor ends', async () => {
  const { calls, fetchPage } = walkOver(
    new Map([[null, { items: null, nextCursor: '', total: '12' }]]),
  );

  const result = await fetchBoardItems(fetchPage);
  assert.deepEqual(result, { items: [], total: null });
  assert.equal(calls.length, 1, 'an empty nextCursor is the last page');

  const infinite = walkOver(new Map([[null, { items: [], nextCursor: null, total: Infinity }]]));
  assert.equal((await fetchBoardItems(infinite.fetchPage)).total, null);
});

test('the pagination loop error explains itself to the user', async () => {
  const { fetchPage } = walkOver(
    new Map([
      [null, { items: itemsRange(0, 1), nextCursor: 'same', total: 3 }],
      ['same', { items: itemsRange(1, 1), nextCursor: 'same', total: null }],
    ]),
  );
  await assert.rejects(fetchBoardItems(fetchPage), (error) => {
    assert.equal(error.code, 'pagination_loop');
    assert.ok(error.message.length > 0);
    return true;
  });
});

test('upsertBoardItem tolerates a missing list or item', () => {
  const item = { id: 'a', createdAt: '2024-01-01T00:00:00.000Z' };
  assert.deepEqual(upsertBoardItem(null, item), [item]);
  const list = [item];
  const same = upsertBoardItem(list, null);
  assert.notEqual(same, list);
  assert.deepEqual(same, list);
});

test('upsertBoardItem orders by date before id', () => {
  const newer = { id: 'z', createdAt: '2024-01-02T00:00:00.000Z' };
  const older = { id: 'a', createdAt: '2024-01-01T00:00:00.000Z' };
  assert.deepEqual(upsertBoardItem([newer], older).map((entry) => entry.id), ['z', 'a']);
});

test('upsertBoardItem keeps a dated item behind entries without a date', () => {
  const undated = { id: 'u', createdAt: 'not a date' };
  const dated = { id: 'd', createdAt: '2024-01-02T00:00:00.000Z' };
  const fresh = { id: 'f', createdAt: '2024-01-03T00:00:00.000Z' };
  assert.deepEqual(upsertBoardItem([undated, dated], fresh).map((entry) => entry.id), ['u', 'f', 'd']);
});

test('removeBoardItem tolerates a missing list', () => {
  assert.deepEqual(removeBoardItem(null, 'a'), []);
});
