// Board changes: one `overlay://board-changed` hint is applied to a board that
// is already fully loaded, without reloading it. This file pins the guards
// (other guild, malformed payload, every fallback reason), the local deletion,
// the single-item read, and the three reasons a late answer is dropped. It
// exercises the applier through fake deps, so data.js keeps only its wrapper.

import assert from 'node:assert/strict';
import test from 'node:test';

import { removeBoardItem, upsertBoardItem } from '../../web/app/core/board-pagination.js';
import { createBoardChangeApplier } from '../../web/app/core/board-changes.js';

const GUILD = 'guild-1';

const item = (id, createdAt, title = id) => ({ id, createdAt, title });

const initialItems = () => [
  item('newest', '2024-01-03T00:00:00.000Z'),
  item('middle', '2024-01-02T00:00:00.000Z'),
  item('oldest', '2024-01-01T00:00:00.000Z'),
];

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

// The fake deps expose every call the applier can make and the mutable state it
// reads through getState(), so a test can change the guild or the epoch while a
// read is pending.
function createHarness(overrides = {}) {
  const state = {
    activeGuildId: GUILD,
    itemsLoaded: true,
    itemsComplete: true,
    items: initialItems(),
    ...overrides,
  };
  const calls = {
    fetchItem: [],
    reload: 0,
    commit: [],
    afterUpsert: 0,
  };
  const order = [];
  const fetches = [];
  let loadsInFlight = 0;
  let epoch = 0;
  const deps = {
    getState: () => state,
    loadsInFlight: () => loadsInFlight,
    loadEpoch: () => epoch,
    fetchItem(guildId, itemId) {
      calls.fetchItem.push({ guildId, itemId });
      const next = deferred();
      fetches.push(next);
      return next.promise;
    },
    reload() {
      calls.reload += 1;
      order.push('reload');
    },
    commit(guildId, items) {
      calls.commit.push({ guildId, items });
      order.push('commit');
      state.items = items;
    },
    afterUpsert() {
      calls.afterUpsert += 1;
      order.push('afterUpsert');
    },
  };
  return {
    apply: createBoardChangeApplier(deps),
    state,
    calls,
    order,
    fetches,
    setLoadsInFlight(value) {
      loadsInFlight = value;
    },
    setEpoch(value) {
      epoch = value;
    },
  };
}

function assertNothingHappened(harness) {
  assert.equal(harness.calls.reload, 0);
  assert.deepEqual(harness.calls.fetchItem, []);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
  assert.deepEqual(harness.order, []);
}

test('a change for another guild is ignored', () => {
  const harness = createHarness({ activeGuildId: 'guild-2' });

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'deleted' });

  assert.equal(result, undefined);
  assertNothingHappened(harness);
});

test('a missing payload or guildId is ignored', () => {
  const harness = createHarness();

  assert.equal(harness.apply(), undefined);
  assert.equal(harness.apply(null), undefined);
  assert.equal(harness.apply({ itemId: 'middle', change: 'deleted' }), undefined);
  assert.equal(harness.apply({ guildId: '', itemId: 'middle', change: 'deleted' }), undefined);

  assertNothingHappened(harness);
});

test('a change without itemId falls back to the full reload', () => {
  const harness = createHarness();

  const result = harness.apply({ guildId: GUILD, change: 'added' });

  assert.equal(result, undefined);
  assert.equal(harness.calls.reload, 1);
  assert.deepEqual(harness.calls.fetchItem, []);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('an unknown change falls back to the full reload', () => {
  const harness = createHarness();

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'moved' });

  assert.equal(result, undefined);
  assert.equal(harness.calls.reload, 1);
  assert.deepEqual(harness.calls.fetchItem, []);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('an unloaded board falls back to the full reload', () => {
  const harness = createHarness({ itemsLoaded: false });

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });

  assert.equal(result, undefined);
  assert.equal(harness.calls.reload, 1);
  assert.deepEqual(harness.calls.fetchItem, []);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a partially loaded board falls back to the full reload', () => {
  const harness = createHarness({ itemsComplete: false });

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });

  assert.equal(result, undefined);
  assert.equal(harness.calls.reload, 1);
  assert.deepEqual(harness.calls.fetchItem, []);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a full load in flight falls back to the full reload', () => {
  const harness = createHarness();
  harness.setLoadsInFlight(1);

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'added' });

  assert.equal(result, undefined);
  assert.equal(harness.calls.reload, 1);
  assert.deepEqual(harness.calls.fetchItem, []);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a deletion commits the item removed and reads nothing', () => {
  const harness = createHarness();
  const before = harness.state.items;

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'deleted' });

  assert.equal(result, undefined);
  assert.equal(harness.calls.fetchItem.length, 0);
  assert.equal(harness.calls.reload, 0);
  assert.equal(harness.calls.afterUpsert, 0);
  assert.equal(harness.calls.commit.length, 1);
  const [{ guildId, items }] = harness.calls.commit;
  assert.equal(guildId, GUILD);
  assert.deepEqual(items, removeBoardItem(before, 'middle'));
  assert.deepEqual(items.map((entry) => entry.id), ['newest', 'oldest']);
  assert.equal(harness.state.items, items);
});

test('an addition reads the item, inserts it in board order, then schedules the refresh', async () => {
  const harness = createHarness();
  const before = harness.state.items;
  const fresh = item('fresh', '2024-01-02T12:00:00.000Z');

  const result = harness.apply({ guildId: GUILD, itemId: 'fresh', change: 'added' });

  assert.ok(result instanceof Promise);
  assert.deepEqual(harness.calls.fetchItem, [{ guildId: GUILD, itemId: 'fresh' }]);
  assert.equal(harness.calls.commit.length, 0);

  harness.fetches[0].resolve({ item: fresh });
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.equal(harness.calls.commit.length, 1);
  assert.equal(harness.calls.commit[0].guildId, GUILD);
  assert.deepEqual(harness.calls.commit[0].items, upsertBoardItem(before, fresh));
  assert.deepEqual(
    harness.calls.commit[0].items.map((entry) => entry.id),
    ['newest', 'fresh', 'middle', 'oldest'],
  );
  assert.equal(harness.state.items, harness.calls.commit[0].items);
  assert.equal(harness.calls.afterUpsert, 1);
  assert.deepEqual(harness.order, ['commit', 'afterUpsert']);
});

test('an update replaces the item in place', async () => {
  const harness = createHarness();
  const before = harness.state.items;
  const replacement = item('middle', '2024-01-02T00:00:00.000Z', 'new title');

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  assert.ok(result instanceof Promise);
  assert.deepEqual(harness.calls.fetchItem, [{ guildId: GUILD, itemId: 'middle' }]);

  harness.fetches[0].resolve({ item: replacement });
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.equal(harness.calls.commit.length, 1);
  assert.deepEqual(harness.calls.commit[0].items, upsertBoardItem(before, replacement));
  assert.deepEqual(
    harness.calls.commit[0].items.map((entry) => entry.id),
    ['newest', 'middle', 'oldest'],
  );
  assert.equal(harness.calls.commit[0].items[1], replacement);
  assert.equal(harness.calls.afterUpsert, 1);
});

test('a read answering without an item falls back to the full reload', async () => {
  const harness = createHarness();

  for (const body of [{}, { item: null }, null, undefined]) {
    const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
    assert.ok(result instanceof Promise);
    harness.fetches.at(-1).resolve(body);
    await result;
  }

  assert.equal(harness.calls.reload, 4);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a read rejecting with item_not_found commits the local removal', async () => {
  const harness = createHarness();
  const before = harness.state.items;
  const error = Object.assign(new Error('item not found'), { code: 'item_not_found' });

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  assert.ok(result instanceof Promise);
  harness.fetches[0].reject(error);
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.equal(harness.calls.afterUpsert, 0);
  assert.equal(harness.calls.commit.length, 1);
  assert.deepEqual(harness.calls.commit[0].items, removeBoardItem(before, 'middle'));
  assert.deepEqual(
    harness.calls.commit[0].items.map((entry) => entry.id),
    ['newest', 'oldest'],
  );
});

test('a read rejecting with another code falls back to the full reload', async () => {
  const harness = createHarness();

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  assert.ok(result instanceof Promise);
  harness.fetches[0].reject(Object.assign(new Error('rate limited'), { code: 'rate_limited' }));
  await result;

  assert.equal(harness.calls.reload, 1);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a newer event for the same item drops the older answer', async () => {
  const harness = createHarness();
  const firstReplace = item('middle', '2024-01-02T00:00:00.000Z', 'first answer');
  const secondReplace = item('middle', '2024-01-02T00:00:00.000Z', 'second answer');

  const first = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  const second = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  assert.equal(harness.calls.fetchItem.length, 2);

  harness.fetches[0].resolve({ item: firstReplace });
  await first;
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);

  harness.fetches[1].resolve({ item: secondReplace });
  await second;

  assert.equal(harness.calls.reload, 0);
  assert.equal(harness.calls.commit.length, 1);
  assert.equal(harness.calls.commit[0].items[1], secondReplace);
  assert.equal(harness.calls.afterUpsert, 1);
});

test('each applier keeps its own per-item sequence', async () => {
  const firstApplier = createHarness();
  const secondApplier = createHarness();
  const firstReplace = item('middle', '2024-01-02T00:00:00.000Z', 'first applier');
  const secondReplace = item('middle', '2024-01-02T00:00:00.000Z', 'second applier');

  const first = firstApplier.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  const second = secondApplier.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });

  // A sequence map shared between appliers would treat one as a newer event for
  // the same media and drop this answer.
  firstApplier.fetches[0].resolve({ item: firstReplace });
  await first;
  assert.equal(firstApplier.calls.commit.length, 1);
  assert.equal(firstApplier.calls.commit[0].items[1], firstReplace);

  secondApplier.fetches[0].resolve({ item: secondReplace });
  await second;
  assert.equal(secondApplier.calls.commit.length, 1);
  assert.equal(secondApplier.calls.commit[0].items[1], secondReplace);
});

test('an epoch change while the read is pending drops the answer', async () => {
  const harness = createHarness();
  const replacement = item('middle', '2024-01-02T00:00:00.000Z', 'stale');

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  harness.setEpoch(1);
  harness.fetches[0].resolve({ item: replacement });
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
  assert.deepEqual(
    harness.state.items.map((entry) => entry.id),
    ['newest', 'middle', 'oldest'],
  );
});

test('an active guild change while the read is pending drops the answer', async () => {
  const harness = createHarness();
  const replacement = item('middle', '2024-01-02T00:00:00.000Z', 'stale');

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  harness.state.activeGuildId = 'guild-2';
  harness.fetches[0].resolve({ item: replacement });
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a rejected read superseded by a newer event is dropped', async () => {
  const harness = createHarness();

  const first = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  const second = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });

  harness.fetches[0].reject(new Error('stale failure'));
  await first;

  assert.equal(harness.calls.reload, 0);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);

  harness.fetches[1].resolve({ item: item('middle', '2024-01-02T00:00:00.000Z', 'second') });
  await second;
});

test('a rejected read after an epoch change is dropped', async () => {
  const harness = createHarness();

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  harness.setEpoch(1);
  harness.fetches[0].reject(new Error('stale failure'));
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});

test('a rejected read after an active guild change is dropped', async () => {
  const harness = createHarness();

  const result = harness.apply({ guildId: GUILD, itemId: 'middle', change: 'updated' });
  harness.state.activeGuildId = 'guild-2';
  harness.fetches[0].reject(Object.assign(new Error('item not found'), { code: 'item_not_found' }));
  await result;

  assert.equal(harness.calls.reload, 0);
  assert.deepEqual(harness.calls.commit, []);
  assert.equal(harness.calls.afterUpsert, 0);
});
