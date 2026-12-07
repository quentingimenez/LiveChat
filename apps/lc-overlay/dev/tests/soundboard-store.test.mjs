// Soundboard tab — the data store (views/soundboard-store.js).
//
// What this file protects, with the server API and the shell commands replaced
// by recorders:
//  - the soundboard is read for the active guild only; a late answer for the
//    guild just left never paints over the new one, and a guest never asks;
//  - a read overtaken by a newer one (same guild) is never painted, leaves no
//    error, and the loading flag lasts as long as the newest read; a read in
//    progress is not asked twice;
//  - a failed refresh keeps the sounds already shown;
//  - every write that lands after a guild switch answers `guild_changed`,
//    repaints nothing, sends nothing more and leaves the new guild alone;
//  - the server's copy of a sound or a category wins over the local guess,
//    an answer about another one is ignored, and each write repaints exactly
//    when what is shown changes (the guess, the rollback, the correction);
//  - unknown sounds or categories, writes before the first read and writes
//    of a device without member are refused with their code, sending nothing;
//  - every sound write sends ALL its settings (the server resets an absent
//    field), and a refused write puts the old value back;
//  - a shortcut is checked by `soundboard_check_accelerator` before the PUT, a
//    refusal or a failed check sends nothing, and `409 accelerator_taken` reads
//    in French; a category's random shortcut follows the same path;
//  - adding (422 not_audible, already there, full), removing, the categories
//    (name rules, 409, cap) and the order (`PUT …/order`, then a re-read when
//    the server refuses it);
//  - a read-only session writes nothing and only plays; a server refusal
//    turns the tab read-only;
//  - the engine commands and their refusals;
//  - `overlay://soundboard-changed` and `overlay://board-changed` re-read the
//    soundboard once, only for this guild and only when it matters, with the
//    injected timers or the default ones; a re-read armed for a guild never
//    runs for it once the guild was left;
//  - playback, cache and conflict pushes reach the listeners, an unknown
//    shape falls back to the defaults, and a failed realtime read keeps what
//    was pushed before.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { createSoundboardStore } from '../../web/app/views/soundboard-store.js';
import { ERROR_MESSAGES } from '../../web/app/views/soundboard-model.js';

function sound(itemId, categoryId, position, settings = {}) {
  return {
    itemId,
    categoryId,
    position,
    volume: settings.volume ?? 100,
    accelerator: settings.accelerator ?? null,
    item: { title: settings.title ?? itemId, kind: 'audio', durationSec: 2, favorite: Boolean(settings.favorite) },
  };
}

function soundboardBody(guildId = '111') {
  return {
    guildId,
    categories: [
      { id: 'c-m', name: 'Mèmes', position: 0, randomAccelerator: 'Ctrl+Alt+M' },
      { id: 'c-b', name: 'Bruitages', position: 1, randomAccelerator: null },
    ],
    entries: [
      sound('s-boom', 'c-m', 0, { volume: 80, accelerator: 'Ctrl+1', title: 'Vine boom', favorite: true }),
      sound('s-bruh', 'c-m', 1, { title: 'Bruh' }),
      sound('s-door', 'c-b', 2, { title: 'Porte' }),
    ],
    limits: { entries: 500, categories: 50 },
  };
}

function httpError(status, code) {
  const error = new Error(`refusé : ${code}`);
  error.status = status;
  error.code = code;
  return error;
}

// Recorder of the API and the shell. `routes` maps "METHOD path" to a function
// (body) => answer or to an Error to throw; GET /overlay/soundboard answers the
// soundboard of the guild by default.
function harness(options = {}) {
  const calls = [];
  const commands = [];
  const timers = [];
  const routes = new Map(Object.entries(options.routes || {}));
  const context = { guildId: '111', role: 'member', guestMode: false, sessionMode: 'normal', ...(options.context || {}) };
  const commandAnswers = new Map(Object.entries(options.commands || {}));
  const store = createSoundboardStore({
    request: async (guildId, method, path, body) => {
      calls.push({ guildId, method, path, body: body === undefined ? null : structuredClone(body) });
      const key = `${method} ${path}`;
      if (routes.has(key)) {
        const answer = routes.get(key);
        const value = typeof answer === 'function' ? await answer(body, guildId) : answer;
        if (value instanceof Error) {
          throw value;
        }
        return value;
      }
      if (key === 'GET /overlay/soundboard') {
        return soundboardBody(guildId);
      }
      return {};
    },
    command: async (name, payload) => {
      commands.push({ name, payload: structuredClone(payload) });
      if (commandAnswers.has(name)) {
        const answer = commandAnswers.get(name);
        const value = typeof answer === 'function' ? await answer(payload) : answer;
        if (value instanceof Error || typeof value === 'string') {
          throw value;
        }
        return value;
      }
      return null;
    },
    context: () => context,
    schedule: (fn, ms) => {
      const timer = { fn, ms, cancelled: false };
      timers.push(timer);
      return timer;
    },
    cancel:
      options.cancel ||
      ((timer) => {
        if (timer) {
          timer.cancelled = true;
        }
      }),
  });
  const events = [];
  store.subscribe((kind) => events.push(kind));
  return {
    store,
    calls,
    commands,
    timers,
    routes,
    context,
    commandAnswers,
    events,
    writes: () => calls.filter((call) => call.method !== 'GET'),
    gets: () => calls.filter((call) => call.method === 'GET'),
    runTimers() {
      const due = timers.splice(0).filter((timer) => !timer.cancelled);
      return Promise.all(due.map((timer) => timer.fn()));
    },
  };
}

async function loaded(options) {
  const env = harness(options);
  await env.store.load('111');
  env.calls.length = 0;
  env.events.length = 0;
  return env;
}

const entryOf = (store, itemId) => store.soundboard.entries.find((value) => value.itemId === itemId);
const categoryOf = (store, categoryId) => store.soundboard.categories.find((value) => value.id === categoryId);
const itemIds = (store) => store.soundboard.entries.map((value) => value.itemId);

// What a write answers when its guild was left while it ran: nothing to show.
const GUILD_LEFT = { ok: false, code: 'guild_changed', message: null };

// A request held until the test answers or refuses it. Use `route` as the
// route; `reached` turns true once the store has sent the request.
function held() {
  let resolve;
  let reject;
  const promise = new Promise((onAnswer, onRefusal) => {
    resolve = onAnswer;
    reject = onRefusal;
  });
  const request = {
    reached: false,
    resolve,
    reject,
    route: () => {
      request.reached = true;
      return promise;
    },
  };
  return request;
}

// Lets the store run until it waits on the network, then says whether it sent
// the held request: a write that never sends fails at once, not by a timeout.
async function sent(request) {
  await new Promise((resolve) => setImmediate(resolve));
  return request.reached;
}

// The soundboard of a second guild: it shares a category id and a sound id
// with the first one (a leak would land on them) and lacks the others.
function otherGuildBody() {
  return {
    guildId: '222',
    categories: [{ id: 'c-m', name: 'Autres mèmes', position: 0, randomAccelerator: null }],
    entries: [sound('s-door', 'c-m', 0, { volume: 60, title: 'Autre porte' })],
    limits: { entries: 500, categories: 50 },
  };
}

test('the soundboard of the active guild is read once and kept in order', async () => {
  const { store, calls, events } = harness();
  assert.equal(store.loaded, false);
  await store.ensureLoaded();
  assert.deepEqual(calls, [{ guildId: '111', method: 'GET', path: '/overlay/soundboard', body: null }]);
  assert.equal(store.loaded, true);
  assert.equal(store.guildId, '111');
  assert.deepEqual(store.soundboard.entries.map((value) => value.itemId), ['s-boom', 's-bruh', 's-door']);
  assert.ok(events.includes('data'));
  // Already loaded for this guild: no second read.
  await store.ensureLoaded();
  assert.equal(calls.length, 1);
});

test('switching guilds reads the new soundboard and drops the late answer of the old one', async () => {
  let release;
  const slow = new Promise((resolve) => {
    release = resolve;
  });
  const env = harness({
    routes: {
      'GET /overlay/soundboard': async (_body, guildId) => {
        if (guildId === '111') {
          await slow;
        }
        return soundboardBody(guildId);
      },
    },
  });
  const first = env.store.ensureLoaded();
  env.context.guildId = '222';
  const second = env.store.ensureLoaded();
  // The new guild shows nothing of the old one while it loads.
  assert.equal(env.store.guildId, '222');
  assert.equal(env.store.loaded, false);
  await second;
  release();
  await first;
  assert.equal(env.store.guildId, '222');
  assert.equal(env.store.soundboard.guildId, '222');
  assert.deepEqual(env.gets().map((call) => call.guildId), ['111', '222']);
});

test('a guest never asks for a soundboard', async () => {
  const env = harness({ context: { role: 'guest', guestMode: true } });
  await env.store.ensureLoaded();
  assert.equal(env.calls.length, 0);
  assert.equal(env.store.access(), 'unavailable');
});

test('a refused read says why and makes the tab unavailable for a device without member', async () => {
  const env = harness({ routes: { 'GET /overlay/soundboard': httpError(403, 'member_required') } });
  await env.store.ensureLoaded();
  assert.equal(env.store.loaded, false);
  assert.equal(env.store.errorCode, 'member_required');
  assert.equal(env.store.access(), 'unavailable');
  // The failed read is not retried on every paint.
  await env.store.ensureLoaded();
  assert.equal(env.gets().length, 1);
});

test('a failed refresh keeps the sounds already shown', async () => {
  const env = await loaded();
  env.routes.set('GET /overlay/soundboard', httpError(503, 'unavailable'));
  await env.store.load('111');
  assert.equal(env.store.loaded, true);
  assert.equal(env.store.soundboard.entries.length, 3);
  assert.ok(env.store.error);
  env.routes.delete('GET /overlay/soundboard');
  await env.store.load('111');
  assert.equal(env.store.error, null);
});

test('a volume change sends every setting of the sound', async () => {
  const env = await loaded({
    routes: { 'PUT /overlay/soundboard/entries/s-boom': (body) => ({ entry: { ...sound('s-boom', 'c-m', 0), ...body } }) },
  });
  const result = await env.store.setVolume('s-boom', 120);
  assert.equal(result.ok, true);
  assert.deepEqual(env.writes(), [
    { guildId: '111', method: 'PUT', path: '/overlay/soundboard/entries/s-boom', body: { categoryId: 'c-m', volume: 120, accelerator: 'Ctrl+1' } },
  ]);
  assert.equal(entryOf(env.store, 's-boom').volume, 120);
  assert.equal(entryOf(env.store, 's-boom').accelerator, 'Ctrl+1');
  // The same value again writes nothing.
  await env.store.setVolume('s-boom', 120);
  assert.equal(env.writes().length, 1);
});

test('a refused volume change puts the old volume back', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/soundboard/entries/s-boom': httpError(400, 'invalid_payload') } });
  const result = await env.store.setVolume('s-boom', 150);
  assert.equal(result.ok, false);
  assert.equal(result.message, ERROR_MESSAGES.invalid_payload);
  assert.equal(entryOf(env.store, 's-boom').volume, 80);
});

test('a shortcut is checked by the shell before it is sent', async () => {
  const env = await loaded({ commands: { soundboard_check_accelerator: { ok: true } } });
  const result = await env.store.setShortcut('s-bruh', 'Ctrl+2');
  assert.equal(result.ok, true);
  assert.deepEqual(env.commands, [{ name: 'soundboard_check_accelerator', payload: { accelerator: 'Ctrl+2', itemId: 's-bruh' } }]);
  assert.deepEqual(env.writes().map((call) => [call.method, call.path, call.body]), [
    ['PUT', '/overlay/soundboard/entries/s-bruh', { categoryId: 'c-m', volume: 100, accelerator: 'Ctrl+2' }],
  ]);
  assert.equal(entryOf(env.store, 's-bruh').accelerator, 'Ctrl+2');
});

test('a shortcut the shell refuses is never sent', async () => {
  const env = await loaded({
    commands: { soundboard_check_accelerator: { ok: false, conflict: { source: 'shortcut', label: 'Stop' } } },
  });
  const result = await env.store.setShortcut('s-bruh', 'Ctrl+Shift+S');
  assert.equal(result.ok, false);
  assert.match(result.message, /Stop/);
  assert.equal(env.writes().length, 0);
  assert.equal(entryOf(env.store, 's-bruh').accelerator, null);
});

test('a shortcut that cannot be checked is not sent either', async () => {
  for (const answer of [new Error('unknown command'), null]) {
    const env = await loaded({ commands: { soundboard_check_accelerator: answer } });
    const result = await env.store.setShortcut('s-bruh', 'Ctrl+2');
    assert.equal(result.ok, false);
    assert.match(result.message, /raccourci/);
    assert.equal(env.writes().length, 0);
  }
});

test('a shortcut taken on another computer reads in French', async () => {
  const env = await loaded({
    commands: { soundboard_check_accelerator: { ok: true } },
    routes: { 'PUT /overlay/soundboard/entries/s-bruh': httpError(409, 'accelerator_taken') },
  });
  const result = await env.store.setShortcut('s-bruh', 'Ctrl+2');
  assert.equal(result.ok, false);
  assert.equal(result.code, 'accelerator_taken');
  assert.equal(result.message, ERROR_MESSAGES.accelerator_taken);
  assert.equal(entryOf(env.store, 's-bruh').accelerator, null);
});

test('clearing a shortcut needs no check and keeps the other settings', async () => {
  const env = await loaded();
  const result = await env.store.setShortcut('s-boom', null);
  assert.equal(result.ok, true);
  assert.equal(env.commands.length, 0);
  assert.deepEqual(env.writes()[0].body, { categoryId: 'c-m', volume: 80, accelerator: null });
  assert.equal(entryOf(env.store, 's-boom').accelerator, null);
  // The same shortcut again writes nothing.
  await env.store.setShortcut('s-boom', null);
  assert.equal(env.writes().length, 1);
});

test('the random shortcut of a category follows the same check', async () => {
  const env = await loaded({ commands: { soundboard_check_accelerator: { ok: true } } });
  assert.equal((await env.store.setCategoryShortcut('c-b', 'Ctrl+Alt+B')).ok, true);
  assert.deepEqual(env.commands[0], { name: 'soundboard_check_accelerator', payload: { accelerator: 'Ctrl+Alt+B', categoryId: 'c-b' } });
  assert.deepEqual(env.writes()[0], { guildId: '111', method: 'PATCH', path: '/overlay/soundboard/categories/c-b', body: { randomAccelerator: 'Ctrl+Alt+B' } });
  assert.equal(env.store.soundboard.categories.find((category) => category.id === 'c-b').randomAccelerator, 'Ctrl+Alt+B');

  env.commandAnswers.set('soundboard_check_accelerator', { ok: false, conflict: { source: 'soundboard_sound', label: 'Vine boom' } });
  const refused = await env.store.setCategoryShortcut('c-b', 'Ctrl+1');
  assert.match(refused.message, /Vine boom/);
  assert.equal(env.writes().length, 1);

  env.routes.set('PATCH /overlay/soundboard/categories/c-m', httpError(409, 'accelerator_taken'));
  env.commandAnswers.set('soundboard_check_accelerator', { ok: true });
  const taken = await env.store.setCategoryShortcut('c-m', 'Ctrl+9');
  assert.equal(taken.message, ERROR_MESSAGES.accelerator_taken);
  assert.equal(env.store.soundboard.categories.find((category) => category.id === 'c-m').randomAccelerator, 'Ctrl+Alt+M');

  env.routes.delete('PATCH /overlay/soundboard/categories/c-m');
  const commandsBefore = env.commands.length;
  assert.equal((await env.store.setCategoryShortcut('c-m', null)).ok, true);
  assert.equal(env.commands.length, commandsBefore);
  assert.deepEqual(env.writes().at(-1).body, { randomAccelerator: null });
});

test('adding a sound of the board', async () => {
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/v-1': (body) => ({
        entry: { itemId: 'v-1', categoryId: body.categoryId, position: 3, volume: 100, accelerator: null, item: { title: 'Chat qui tombe', kind: 'video', durationSec: 6, favorite: false } },
      }),
    },
  });
  const result = await env.store.addSound('v-1', 'c-b');
  assert.equal(result.ok, true);
  assert.deepEqual(env.writes(), [
    { guildId: '111', method: 'PUT', path: '/overlay/soundboard/entries/v-1', body: { categoryId: 'c-b', volume: 100, accelerator: null } },
  ]);
  assert.equal(entryOf(env.store, 'v-1').categoryId, 'c-b');
});

test('adding without a usable answer re-reads the soundboard', async () => {
  const env = await loaded();
  assert.equal((await env.store.addSound('v-1')).ok, true);
  assert.deepEqual(env.writes()[0].body, { categoryId: null, volume: 100, accelerator: null });
  assert.equal(env.gets().length, 1);
});

test('a sound already there, a silent media or a full soundboard is refused', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/soundboard/entries/i-1': httpError(422, 'not_audible') } });
  // Already a sound: a PUT would reset its settings, so nothing is sent.
  const twice = await env.store.addSound('s-boom');
  assert.equal(twice.ok, false);
  assert.equal(env.writes().length, 0);
  assert.equal(entryOf(env.store, 's-boom').volume, 80);

  const silent = await env.store.addSound('i-1');
  assert.equal(silent.message, ERROR_MESSAGES.not_audible);
  assert.equal(entryOf(env.store, 'i-1'), undefined);

  env.store.soundboard.limits.entries = 3;
  const full = await env.store.addSound('v-2');
  assert.equal(full.code, 'soundboard_full');
  assert.equal(env.writes().length, 1);
});

test('removing a sound, and putting it back when the server refuses', async () => {
  const env = await loaded();
  assert.equal((await env.store.removeSound('s-bruh')).ok, true);
  assert.deepEqual(env.writes()[0], { guildId: '111', method: 'DELETE', path: '/overlay/soundboard/entries/s-bruh', body: null });
  assert.equal(entryOf(env.store, 's-bruh'), undefined);

  env.routes.set('DELETE /overlay/soundboard/entries/s-boom', httpError(503, 'unavailable'));
  const refused = await env.store.removeSound('s-boom');
  assert.equal(refused.ok, false);
  assert.deepEqual(env.store.soundboard.entries.map((value) => value.itemId), ['s-boom', 's-door']);
});

test('creating, renaming and deleting a category', async () => {
  const env = await loaded({
    routes: {
      'POST /overlay/soundboard/categories': (body) => ({ category: { id: 'c-new', name: body.name, position: 2, randomAccelerator: null } }),
      'PATCH /overlay/soundboard/categories/c-b': (body) => ({ category: { id: 'c-b', name: body.name, position: 1, randomAccelerator: null } }),
    },
  });
  assert.equal((await env.store.createCategory('  Ambiances ')).ok, true);
  assert.deepEqual(env.writes()[0], { guildId: '111', method: 'POST', path: '/overlay/soundboard/categories', body: { name: 'Ambiances' } });
  assert.deepEqual(env.store.soundboard.categories.map((category) => category.id), ['c-m', 'c-b', 'c-new']);

  assert.equal((await env.store.renameCategory('c-b', 'Portes')).ok, true);
  assert.deepEqual(env.writes()[1].body, { name: 'Portes' });
  assert.equal(env.store.soundboard.categories[1].name, 'Portes');
  // The same name again writes nothing.
  await env.store.renameCategory('c-b', ' Portes ');
  assert.equal(env.writes().length, 2);

  assert.equal((await env.store.deleteCategory('c-m')).ok, true);
  assert.deepEqual(env.writes()[2], { guildId: '111', method: 'DELETE', path: '/overlay/soundboard/categories/c-m', body: null });
  // Its sounds stay, unsorted.
  assert.equal(entryOf(env.store, 's-boom').categoryId, null);
  assert.equal(entryOf(env.store, 's-bruh').categoryId, null);
  assert.deepEqual(env.store.soundboard.categories.map((category) => category.id), ['c-b', 'c-new']);
});

test('a bad, taken or extra category name is refused', async () => {
  const env = await loaded({ routes: { 'POST /overlay/soundboard/categories': httpError(409, 'category_name_taken') } });
  const blank = await env.store.createCategory('   ');
  assert.equal(blank.ok, false);
  assert.equal(env.writes().length, 0);
  const taken = await env.store.createCategory('Mèmes');
  assert.equal(taken.message, ERROR_MESSAGES.category_name_taken);
  assert.equal(env.store.soundboard.categories.length, 2);
  env.store.soundboard.limits.categories = 2;
  const full = await env.store.createCategory('Encore');
  assert.equal(full.code, 'soundboard_categories_full');
  assert.equal(env.writes().length, 1);
  const badRename = await env.store.renameCategory('c-m', 'x'.repeat(65));
  assert.equal(badRename.ok, false);
  assert.equal(env.writes().length, 1);
});

test('a deleted category comes back from the server when its deletion fails', async () => {
  const env = await loaded({ routes: { 'DELETE /overlay/soundboard/categories/c-m': httpError(404, 'category_not_found') } });
  const result = await env.store.deleteCategory('c-m');
  assert.equal(result.message, ERROR_MESSAGES.category_not_found);
  assert.equal(env.gets().length, 1);
  assert.deepEqual(env.store.soundboard.categories.map((category) => category.id), ['c-m', 'c-b']);
});

test('moving a sound into another category writes its category, then the order', async () => {
  const env = await loaded();
  const result = await env.store.moveEntry('s-door', { categoryId: 'c-m', beforeItemId: 's-boom' });
  assert.equal(result.ok, true);
  assert.deepEqual(env.writes(), [
    { guildId: '111', method: 'PUT', path: '/overlay/soundboard/entries/s-door', body: { categoryId: 'c-m', volume: 100, accelerator: null } },
    { guildId: '111', method: 'PUT', path: '/overlay/soundboard/order', body: { categories: ['c-m', 'c-b'], entries: ['s-door', 's-boom', 's-bruh'] } },
  ]);
  assert.equal(entryOf(env.store, 's-door').categoryId, 'c-m');
});

test('moving a sound inside its category only writes the order', async () => {
  const env = await loaded();
  await env.store.moveEntry('s-bruh', { categoryId: 'c-m', beforeItemId: 's-boom' });
  assert.deepEqual(env.writes().map((call) => call.path), ['/overlay/soundboard/order']);
  assert.deepEqual(env.writes()[0].body.entries, ['s-bruh', 's-boom', 's-door']);
  // A drop on its own place writes nothing.
  env.calls.length = 0;
  const same = await env.store.moveEntry('s-bruh', { categoryId: 'c-m', beforeItemId: 's-boom' });
  assert.equal(same.ok, true);
  assert.equal(env.calls.length, 0);
});

test('a move that finishes after a guild switch sends the order of its own guild', async () => {
  let release;
  const held = new Promise((resolve) => {
    release = resolve;
  });
  const other = {
    guildId: '222',
    categories: [{ id: 'c-z', name: 'Autre', position: 0, randomAccelerator: null }],
    entries: [sound('x-1', 'c-z', 0)],
    limits: { entries: 500, categories: 50 },
  };
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/s-door': async () => {
        await held;
        return {};
      },
      'GET /overlay/soundboard': (_body, guildId) => (guildId === '222' ? other : soundboardBody(guildId)),
    },
  });
  // The category write is still running when the member opens another guild.
  const moving = env.store.moveEntry('s-door', { categoryId: 'c-m', beforeItemId: 's-boom' });
  env.context.guildId = '222';
  await env.store.ensureLoaded();
  release();
  await moving;
  const order = env.writes().find((call) => call.path === '/overlay/soundboard/order');
  assert.deepEqual(order, {
    guildId: '111',
    method: 'PUT',
    path: '/overlay/soundboard/order',
    body: { categories: ['c-m', 'c-b'], entries: ['s-door', 's-boom', 's-bruh'] },
  });
  // The guild now shown is untouched.
  assert.deepEqual(env.store.soundboard.entries.map((value) => value.itemId), ['x-1']);
});

test('an order refused by the server is read again', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/soundboard/order': httpError(409, 'order_mismatch') } });
  const result = await env.store.moveCategory('c-b', 'c-m');
  assert.equal(result.ok, false);
  assert.equal(result.message, ERROR_MESSAGES.order_mismatch);
  assert.deepEqual(env.writes()[0].body.categories, ['c-b', 'c-m']);
  assert.equal(env.gets().length, 1);
  assert.deepEqual(env.store.soundboard.categories.map((category) => category.id), ['c-m', 'c-b']);
});

test('a read-only session writes nothing but still plays', async () => {
  const env = await loaded({ context: { guestMode: true } });
  assert.equal(env.store.access(), 'readonly');
  const attempts = [
    env.store.setVolume('s-boom', 10),
    env.store.setShortcut('s-boom', 'Ctrl+5'),
    env.store.setCategoryShortcut('c-m', 'Ctrl+6'),
    env.store.addSound('v-1'),
    env.store.removeSound('s-boom'),
    env.store.createCategory('X'),
    env.store.renameCategory('c-m', 'Y'),
    env.store.deleteCategory('c-m'),
    env.store.moveEntry('s-bruh', { categoryId: 'c-m', beforeItemId: 's-boom' }),
    env.store.moveCategory('c-b', 'c-m'),
    env.store.toggleFavorite('s-bruh'),
  ];
  for (const result of await Promise.all(attempts)) {
    assert.equal(result.ok, false);
    assert.equal(result.code, 'read_only_session');
    assert.equal(result.message, ERROR_MESSAGES.read_only_session);
  }
  assert.equal(env.calls.length, 0);
  assert.equal(env.commands.length, 0);
  assert.equal((await env.store.play('s-boom')).ok, true);
  assert.deepEqual(env.commands, [{ name: 'soundboard_play', payload: { itemId: 's-boom' } }]);
});

test('a write the server refuses as read-only turns the tab read-only', async () => {
  const env = await loaded({ routes: { 'DELETE /overlay/soundboard/entries/s-boom': httpError(403, 'read_only_session') } });
  assert.equal(env.store.access(), 'full');
  await env.store.removeSound('s-boom');
  assert.equal(env.store.access(), 'readonly');
  assert.ok(env.events.includes('data'));
});

test('a favorite flips on the board item and comes back when refused', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/media-board/items/s-bruh/favorite': (body) => ({ favorite: body.favorite }) } });
  assert.equal((await env.store.toggleFavorite('s-bruh')).ok, true);
  assert.deepEqual(env.writes()[0], { guildId: '111', method: 'PUT', path: '/overlay/media-board/items/s-bruh/favorite', body: { favorite: true } });
  assert.equal(entryOf(env.store, 's-bruh').item.favorite, true);
  env.routes.set('PUT /overlay/media-board/items/s-boom/favorite', httpError(503, 'unavailable'));
  assert.equal((await env.store.toggleFavorite('s-boom')).ok, false);
  assert.equal(entryOf(env.store, 's-boom').item.favorite, true);
});

test('an engine refusal is read for the sound or the pick asked', async () => {
  const env = await loaded({
    commands: { soundboard_play: 'not_cached', soundboard_random: 'unknown_item', soundboard_next: 'not_cached', soundboard_previous: 'unknown_item' },
  });
  env.store.applyCache({ items: { 's-boom': 'pending', 's-door': 'failed' } });
  assert.match((await env.store.play('s-boom')).message, /encore en téléchargement/);
  // A sound marked unavailable here will not be downloaded later.
  assert.match((await env.store.play('s-door')).message, /n’a pas pu être téléchargé/);
  env.commandAnswers.set('soundboard_play', 'unknown_item');
  assert.match((await env.store.play('s-bruh')).message, /pas encore synchronisé/);
  // The soundboard shown has sounds: the engine's copy lags behind.
  assert.match((await env.store.random('c-m')).message, /pas encore synchronisés/);
  assert.match((await env.store.random(null)).message, /pas encore synchronisés/);
  assert.match((await env.store.transport('previous')).message, /pas encore synchronisés/);
  assert.match((await env.store.transport('next')).message, /Aucun son n’est prêt sur cet appareil/);
  env.commandAnswers.set('soundboard_random', 'not_cached');
  assert.match((await env.store.random('c-b')).message, /Aucun son de cette catégorie n’est prêt/);
  assert.match((await env.store.random(null)).message, /Aucun son n’est prêt sur cet appareil/);
  // Replay plays the last sound again: one sound, not a pick.
  env.commandAnswers.set('soundboard_replay', 'not_cached');
  assert.match((await env.store.transport('replay')).message, /Ce son est encore en téléchargement/);
});

test('a pick refused on an empty soundboard or category says it has no sound', async () => {
  const env = await loaded({ commands: { soundboard_random: 'unknown_item', soundboard_next: 'unknown_item' } });
  env.store.soundboard.categories.push({ id: 'c-x', name: 'Vide', position: 2, randomAccelerator: null });
  assert.match((await env.store.random('c-x')).message, /Cette catégorie n’a aucun son/);
  env.store.soundboard.entries.length = 0;
  assert.match((await env.store.random(null)).message, /Ta soundboard n’a aucun son/);
  assert.match((await env.store.transport('next')).message, /Ta soundboard n’a aucun son/);
});

test('the engine commands and their refusals', async () => {
  const env = await loaded({ commands: { soundboard_play: 'not_cached', soundboard_next: new Error('no_engine') } });
  const refused = await env.store.play('s-boom');
  assert.equal(refused.ok, false);
  assert.equal(refused.code, 'not_cached');
  assert.match(refused.message, /téléchargement/);
  for (const [action, name] of [
    ['stop', 'soundboard_stop'],
    ['pause_toggle', 'soundboard_pause_toggle'],
    ['replay', 'soundboard_replay'],
    ['previous', 'soundboard_previous'],
  ]) {
    assert.equal((await env.store.transport(action)).ok, true, action);
    assert.deepEqual(env.commands.at(-1), { name, payload: {} });
  }
  const next = await env.store.transport('next');
  assert.match(next.message, /moteur audio/);
  assert.equal((await env.store.transport('rewind')).ok, false);
  assert.deepEqual(env.commands.at(-1).name, 'soundboard_next');
  await env.store.random(null);
  assert.deepEqual(env.commands.at(-1), { name: 'soundboard_random', payload: { categoryId: null } });
  await env.store.random('c-b');
  assert.deepEqual(env.commands.at(-1), { name: 'soundboard_random', payload: { categoryId: 'c-b' } });
});

test('a soundboard change of this guild re-reads it once', async () => {
  const env = await loaded();
  env.store.handleSoundboardChanged({ guildId: '111' });
  env.store.handleSoundboardChanged({ guildId: '111' });
  env.store.handleSoundboardChanged({ guildId: '999' });
  env.store.handleSoundboardChanged(null);
  await env.runTimers();
  assert.equal(env.gets().length, 1);
});

test('a board change re-reads the soundboard only when one of its sounds moved', async () => {
  const env = await loaded();
  env.store.handleBoardChanged({ guildId: '111', itemId: 'v-9', change: 'added' });
  env.store.handleBoardChanged({ guildId: '111', itemId: 'v-9', change: 'deleted' });
  env.store.handleBoardChanged({ guildId: '999', itemId: 's-boom', change: 'deleted' });
  await env.runTimers();
  assert.equal(env.gets().length, 0);
  env.store.handleBoardChanged({ guildId: '111', itemId: 's-boom', change: 'deleted' });
  await env.runTimers();
  assert.equal(env.gets().length, 1);
  env.store.handleBoardChanged({ guildId: '111', itemId: 's-bruh', change: 'updated' });
  await env.runTimers();
  assert.equal(env.gets().length, 2);
  // A hint without detail re-reads too.
  env.store.handleBoardChanged({ guildId: '111' });
  await env.runTimers();
  assert.equal(env.gets().length, 3);
});

test('a board change before the first read does nothing', async () => {
  const env = harness();
  env.store.handleBoardChanged({ guildId: '111', itemId: 's-boom', change: 'deleted' });
  env.store.handleSoundboardChanged({ guildId: '111' });
  await env.runTimers();
  assert.equal(env.calls.length, 0);
});

test('playback, cache and conflict pushes reach the listeners', async () => {
  const env = await loaded({
    commands: {
      soundboard_playback_get: { playing: [{ itemId: 's-boom', positionMs: 10, durationMs: 100, paused: false }], mode: 'overlap' },
      soundboard_cache_get: { items: { 's-boom': 'ready', 's-bruh': 'pending' } },
      shortcut_conflicts_get: [
        { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' },
        { accelerator: 'F9', source: 'media_binding', itemId: 'v-1', reason: 'conflict' },
      ],
    },
  });
  await env.store.refreshRealtime();
  assert.deepEqual(env.commands.map((call) => call.name).sort(), ['shortcut_conflicts_get', 'soundboard_cache_get', 'soundboard_playback_get']);
  assert.equal(env.store.playback.mode, 'overlap');
  assert.equal(env.store.cache.items['s-bruh'], 'pending');
  assert.equal(env.store.lostCount(), 1);
  assert.deepEqual([...new Set(env.events)].sort(), ['cache', 'conflicts', 'playback']);

  env.store.applyPlayback({ playing: [], mode: 'cut' });
  assert.equal(env.store.playback.playing.length, 0);
  env.store.applyPlayback('garbage');
  assert.deepEqual(env.store.playback, { playing: [], mode: 'cut' });
  env.store.applyCache(null);
  assert.deepEqual(env.store.cache, { items: {} });
  env.store.applyConflicts(undefined);
  assert.equal(env.store.lostCount(), 0);
});

test('the realtime reads survive a shell without the commands', async () => {
  const env = await loaded({
    commands: {
      soundboard_playback_get: new Error('unknown command'),
      soundboard_cache_get: new Error('unknown command'),
      shortcut_conflicts_get: new Error('unknown command'),
    },
  });
  await env.store.refreshRealtime();
  assert.deepEqual(env.store.playback, { playing: [], mode: 'cut' });
  assert.equal(env.store.lostCount(), 0);
});

test('a write that lands after a guild switch leaves the new guild alone', async () => {
  let release;
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/s-boom': () =>
        new Promise((resolve) => {
          release = () => resolve({ entry: { ...sound('s-boom', 'c-m', 0), volume: 5 } });
        }),
    },
  });
  const pending = env.store.setVolume('s-boom', 5);
  env.context.guildId = '222';
  await env.store.ensureLoaded();
  release();
  const result = await pending;
  assert.equal(result.ok, false);
  assert.equal(env.store.guildId, '222');
  assert.equal(entryOf(env.store, 's-boom').volume, 80);
});

test('a fresh store shows nothing, reads nothing and lets a member edit', async () => {
  const env = harness();
  assert.equal(env.store.guildId, null);
  assert.equal(env.store.loaded, false);
  assert.equal(env.store.loading, false);
  assert.equal(env.store.error, null);
  assert.deepEqual(env.store.playback, { playing: [], mode: 'cut' });
  assert.deepEqual(env.store.cache, { items: {} });
  assert.deepEqual(env.store.conflicts, []);
  assert.equal(env.store.access(), 'full');
  // Without a guild there is nothing to read, and nothing is pending.
  await env.store.load();
  assert.deepEqual(env.calls, []);
  assert.equal(env.store.loading, false);
  assert.deepEqual(env.events, []);
});

test('a listener that unsubscribes hears nothing more', async () => {
  const env = await loaded();
  const heard = [];
  const stop = env.store.subscribe((kind) => heard.push(kind));
  env.store.applyCache({ items: {} });
  stop();
  env.store.applyCache({ items: {} });
  assert.deepEqual(heard, ['cache']);
  assert.deepEqual(env.events, ['cache', 'cache']);
});

test('without injected timers, hints in a row still give one re-read', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const gets = [];
  const store = createSoundboardStore({
    request: async (guildId, method, path) => {
      gets.push(`${method} ${path} ${guildId}`);
      return soundboardBody(guildId);
    },
    command: async () => null,
    context: () => ({ guildId: '111', role: 'member', guestMode: false, sessionMode: 'normal' }),
  });
  await store.load('111');
  gets.length = 0;
  store.handleSoundboardChanged({ guildId: '111' });
  store.handleSoundboardChanged({ guildId: '111' });
  assert.deepEqual(gets, []);
  t.mock.timers.tick(1000);
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(gets, ['GET /overlay/soundboard 111']);
});

test('a read in progress is asked once, and its loading flag ends with it', async () => {
  const read = held();
  const env = harness({ routes: { 'GET /overlay/soundboard': read.route } });
  const first = env.store.ensureLoaded();
  assert.equal(env.store.loading, true);
  // Not awaited: a second read would be sent at once, and would stay held.
  env.store.ensureLoaded();
  assert.equal(env.gets().length, 1);
  read.resolve(soundboardBody('111'));
  await first;
  assert.equal(env.store.loaded, true);
  assert.equal(env.store.loading, false);
  // A failed refresh ends its loading flag too.
  env.routes.set('GET /overlay/soundboard', httpError(503, 'unavailable'));
  await env.store.load('111');
  assert.ok(env.store.error);
  assert.equal(env.store.loading, false);
});

// GET routes held one by one, in the order the store sends them.
function heldReads() {
  const reads = [];
  return {
    reads,
    route: () => {
      const read = held();
      reads.push(read);
      return read.route();
    },
  };
}

test('a read overtaken by a newer one of the same guild is never painted', async () => {
  const { reads, route } = heldReads();
  const env = harness({ routes: { 'GET /overlay/soundboard': route } });
  const older = env.store.load('111');
  const newer = env.store.load('111');
  // The older read lands first, with an outdated soundboard.
  reads[0].resolve({ ...soundboardBody('111'), entries: [sound('s-old', null, 0)] });
  await older;
  assert.equal(env.store.loaded, false);
  assert.deepEqual(itemIds(env.store), []);
  assert.deepEqual(env.events, []);
  // The newer read still runs: the tab keeps loading and asks nothing more.
  assert.equal(env.store.loading, true);
  // Not awaited: a third read would be sent at once, and would stay held.
  env.store.ensureLoaded();
  assert.equal(reads.length, 2);
  reads[1].resolve(soundboardBody('111'));
  await newer;
  assert.equal(env.store.loading, false);
  assert.deepEqual(itemIds(env.store), ['s-boom', 's-bruh', 's-door']);
});

test('a failed read overtaken by a newer one leaves no error behind', async () => {
  const { reads, route } = heldReads();
  const env = harness({ routes: { 'GET /overlay/soundboard': route } });
  const older = env.store.load('111');
  const newer = env.store.load('111');
  reads[1].resolve(soundboardBody('111'));
  await newer;
  env.events.length = 0;
  reads[0].reject(httpError(503, 'unavailable'));
  await older;
  assert.equal(env.store.error, null);
  assert.equal(env.store.errorCode, null);
  assert.equal(env.store.loaded, true);
  assert.deepEqual(env.events, []);
});

test('a read that lands after the view reset the store paints nothing', async () => {
  for (const outcome of ['answered', 'refused']) {
    const read = held();
    const env = harness({ routes: { 'GET /overlay/soundboard': read.route } });
    const pending = env.store.load('111');
    // What resetSoundboardForTests (views/soundboard.js) does between tests.
    env.store.guildId = null;
    env.store.loaded = false;
    env.store.loading = false;
    env.store.error = null;
    env.store.errorCode = null;
    if (outcome === 'answered') {
      read.resolve(soundboardBody('111'));
    } else {
      read.reject(httpError(503, 'unavailable'));
    }
    await pending;
    assert.equal(env.store.loaded, false, outcome);
    assert.equal(env.store.error, null, outcome);
    assert.deepEqual(itemIds(env.store), [], outcome);
    assert.deepEqual(env.events, [], outcome);
  }
});

test('a re-read hint without a guild arms no timer', () => {
  const env = harness();
  env.store.reloadSoon();
  assert.equal(env.timers.length, 0);
});

test('a re-read armed for a guild never runs for it after a switch, even when its timer still fires', async () => {
  // A scheduler that cannot take a timer back.
  const env = await loaded({ cancel: () => {} });
  env.store.handleSoundboardChanged({ guildId: '111' });
  env.context.guildId = '222';
  await env.store.ensureLoaded();
  await env.runTimers();
  assert.equal(env.store.guildId, '222');
  assert.deepEqual(env.gets().map((call) => call.guildId), ['222']);
});

test('a soundboard change of another guild, or without a guild, re-reads nothing', async () => {
  for (const payload of [{ guildId: '999' }, null, {}, { guildId: '' }]) {
    const env = await loaded();
    env.store.handleSoundboardChanged(payload);
    await env.runTimers();
    assert.equal(env.gets().length, 0, JSON.stringify(payload));
  }
  const env = await loaded();
  env.store.handleSoundboardChanged({ guildId: '111' });
  await env.runTimers();
  assert.equal(env.gets().length, 1);
});

test('a board change re-reads on a missing item or an unknown kind, never on an addition or an unrelated update', async () => {
  const cases = [
    [{ guildId: '111', change: 'updated' }, 1],
    [{ guildId: '111', itemId: 'v-9', change: 'moved' }, 1],
    [{ guildId: '111', itemId: 'v-9', change: 'updated' }, 0],
    [{ guildId: '111', itemId: 's-boom', change: 'added' }, 0],
  ];
  for (const [payload, expected] of cases) {
    const env = await loaded();
    env.store.handleBoardChanged(payload);
    await env.runTimers();
    assert.equal(env.gets().length, expected, JSON.stringify(payload));
  }
});

test('a sound or a category that is not in the soundboard is refused without a request', async () => {
  const body = soundboardBody('111');
  // A sound whose board summary is missing cannot carry a favorite.
  body.entries.push({ itemId: 'bare', categoryId: null, position: 3, volume: 100, accelerator: null });
  const env = await loaded({ routes: { 'GET /overlay/soundboard': body }, commands: { soundboard_check_accelerator: { ok: true } } });
  const sounds = [
    await env.store.setVolume('ghost', 50),
    await env.store.setShortcut('ghost', 'Ctrl+3'),
    await env.store.toggleFavorite('ghost'),
    await env.store.toggleFavorite('bare'),
  ];
  for (const result of sounds) {
    assert.deepEqual(result, { ok: false, code: 'item_not_found', message: ERROR_MESSAGES.item_not_found });
  }
  const categories = [await env.store.setCategoryShortcut('c-ghost', 'Ctrl+4'), await env.store.renameCategory('c-ghost', 'Nom')];
  for (const result of categories) {
    assert.deepEqual(result, { ok: false, code: 'category_not_found', message: ERROR_MESSAGES.category_not_found });
  }
  assert.deepEqual(env.calls, []);
  assert.deepEqual(env.commands, []);
  assert.deepEqual(env.events, []);
});

test('a volume change paints at once, before the server answers', async () => {
  const put = held();
  const env = await loaded({ routes: { 'PUT /overlay/soundboard/entries/s-bruh': put.route } });
  const pending = env.store.setVolume('s-bruh', 150);
  assert.ok(await sent(put));
  assert.equal(entryOf(env.store, 's-bruh').volume, 150);
  assert.deepEqual(env.events, ['data']);
  put.resolve({});
  assert.deepEqual(await pending, { ok: true });
  assert.deepEqual(env.events, ['data']);
});

test('a refused volume change repaints the old volume', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/soundboard/entries/s-boom': httpError(503, 'unavailable') } });
  assert.equal((await env.store.setVolume('s-boom', 150)).ok, false);
  assert.equal(entryOf(env.store, 's-boom').volume, 80);
  assert.deepEqual(env.events, ['data', 'data']);
});

test('a refused volume change does not undo a newer one', async () => {
  const first = held();
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/s-boom': (body) =>
        body.volume === 120 ? first.route() : { entry: sound('s-boom', 'c-m', 0, { volume: body.volume, accelerator: 'Ctrl+1' }) },
    },
  });
  const slow = env.store.setVolume('s-boom', 120);
  assert.ok(await sent(first));
  assert.equal((await env.store.setVolume('s-boom', 150)).ok, true);
  first.reject(httpError(503, 'unavailable'));
  assert.equal((await slow).ok, false);
  assert.equal(entryOf(env.store, 's-boom').volume, 150);
});

test("the server's copy of a sound wins over the local guess", async () => {
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/s-bruh': () => ({
        entry: { itemId: 's-bruh', categoryId: 'c-m', position: 1, volume: 110, accelerator: 'Control+2', item: { title: 'Bruh (remix)', kind: 'audio', durationSec: 3, favorite: false } },
      }),
    },
  });
  assert.equal((await env.store.setVolume('s-bruh', 120)).ok, true);
  assert.equal(entryOf(env.store, 's-bruh').volume, 110);
  assert.equal(entryOf(env.store, 's-bruh').accelerator, 'Control+2');
  assert.equal(entryOf(env.store, 's-bruh').item.title, 'Bruh (remix)');
  // An answer without the item summary keeps the one shown.
  env.routes.set('PUT /overlay/soundboard/entries/s-bruh', () => ({ entry: { itemId: 's-bruh', categoryId: 'c-m', volume: 90, accelerator: null } }));
  assert.equal((await env.store.setVolume('s-bruh', 90)).ok, true);
  assert.equal(entryOf(env.store, 's-bruh').accelerator, null);
  assert.equal(entryOf(env.store, 's-bruh').item.title, 'Bruh (remix)');
  // An answer about another sound changes nothing.
  env.routes.set('PUT /overlay/soundboard/entries/s-bruh', () => ({ entry: { itemId: 's-door', volume: 5, accelerator: 'Ctrl+5', item: { title: 'Porte' } } }));
  assert.equal((await env.store.setVolume('s-bruh', 70)).ok, true);
  assert.equal(entryOf(env.store, 's-bruh').volume, 70);
  assert.equal(entryOf(env.store, 's-bruh').accelerator, null);
  assert.equal(entryOf(env.store, 's-bruh').item.title, 'Bruh (remix)');
  assert.equal(entryOf(env.store, 's-door').volume, 100);
});

test("a volume answer that changes what the sound shows repaints it, an echo does not", async () => {
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/s-bruh': (body) =>
        body.volume === 120
          ? { entry: { itemId: 's-bruh', categoryId: 'c-m', volume: 110, accelerator: 'Control+2', item: { title: 'Bruh (remix)', kind: 'audio', durationSec: 3, favorite: false } } }
          : { entry: { ...sound('s-bruh', 'c-m', 1, { title: 'Bruh (remix)', accelerator: 'Control+2' }), volume: body.volume, item: { ...entryOf(env.store, 's-bruh').item } } },
    },
  });
  const shown = [];
  env.store.subscribe(() => {
    const entry = entryOf(env.store, 's-bruh');
    shown.push(`${entry.volume} ${entry.accelerator} ${entry.item.title}`);
  });
  assert.equal((await env.store.setVolume('s-bruh', 120)).ok, true);
  assert.deepEqual(shown, ['120 null Bruh', '110 Control+2 Bruh (remix)']);
  assert.deepEqual(env.events, ['data', 'data'], 'both are data changes, painted as such');
  // The server agrees with what is shown: nothing more to paint.
  assert.equal((await env.store.setVolume('s-bruh', 90)).ok, true);
  assert.deepEqual(shown.slice(2), ['90 Control+2 Bruh (remix)']);
});

test('the answer of an older volume change does not undo a newer one', async () => {
  const first = held();
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/s-boom': (body) =>
        body.volume === 120 ? first.route() : { entry: sound('s-boom', 'c-m', 0, { volume: body.volume, accelerator: 'Ctrl+1', title: 'Vine boom', favorite: true }) },
    },
  });
  const slow = env.store.setVolume('s-boom', 120);
  assert.ok(await sent(first));
  assert.equal((await env.store.setVolume('s-boom', 150)).ok, true);
  first.resolve({ entry: sound('s-boom', 'c-m', 0, { volume: 120, accelerator: 'Ctrl+1', title: 'Vine boom', favorite: true }) });
  assert.equal((await slow).ok, true);
  assert.equal(entryOf(env.store, 's-boom').volume, 150);
});

test('a shortcut is trimmed, a blank one clears it, and a saved one repaints once', async () => {
  const env = await loaded({ commands: { soundboard_check_accelerator: { ok: true } } });
  assert.equal((await env.store.setShortcut('s-bruh', '  Ctrl+2  ')).ok, true);
  assert.deepEqual(env.commands, [{ name: 'soundboard_check_accelerator', payload: { accelerator: 'Ctrl+2', itemId: 's-bruh' } }]);
  assert.equal(env.writes()[0].body.accelerator, 'Ctrl+2');
  assert.equal(entryOf(env.store, 's-bruh').accelerator, 'Ctrl+2');
  assert.deepEqual(env.events, ['data']);
  assert.equal((await env.store.setShortcut('s-boom', '   ')).ok, true);
  assert.equal(env.commands.length, 1);
  assert.equal(env.writes()[1].body.accelerator, null);
  assert.equal(entryOf(env.store, 's-boom').accelerator, null);
});

test('a shortcut refused by the shell comes back as a shortcut conflict', async () => {
  const env = await loaded({
    commands: { soundboard_check_accelerator: { ok: false, conflict: { source: 'media_binding', label: 'Chat qui tombe' } } },
  });
  const result = await env.store.setShortcut('s-bruh', 'F9');
  assert.equal(result.code, 'shortcut_conflict');
  assert.match(result.message, /Chat qui tombe/);
  assert.equal(env.writes().length, 0);
});

test('a category shortcut already set is neither checked nor sent', async () => {
  const env = await loaded({ commands: { soundboard_check_accelerator: { ok: true } } });
  assert.deepEqual(await env.store.setCategoryShortcut('c-m', ' Ctrl+Alt+M '), { ok: true });
  assert.deepEqual(await env.store.setCategoryShortcut('c-b', null), { ok: true });
  assert.deepEqual(await env.store.setCategoryShortcut('c-b', ''), { ok: true });
  assert.deepEqual(env.commands, []);
  assert.deepEqual(env.calls, []);
  assert.deepEqual(env.events, []);
});

test("a saved category shortcut repaints once and keeps the server's copy", async () => {
  const env = await loaded({
    commands: { soundboard_check_accelerator: { ok: true } },
    // The server answers without the name: the name shown stays.
    routes: { 'PATCH /overlay/soundboard/categories/c-b': (body) => ({ category: { id: 'c-b', randomAccelerator: body.randomAccelerator } }) },
  });
  assert.equal((await env.store.setCategoryShortcut('c-b', 'Ctrl+Alt+B')).ok, true);
  assert.equal(categoryOf(env.store, 'c-b').randomAccelerator, 'Ctrl+Alt+B');
  assert.equal(categoryOf(env.store, 'c-b').name, 'Bruitages');
  assert.deepEqual(env.events, ['data']);
});

test("the server's copy of a category wins, and an answer about another one is ignored", async () => {
  const env = await loaded({
    routes: {
      'PATCH /overlay/soundboard/categories/c-b': () => ({ category: { id: 'c-b', name: 'Portes du fond', position: 1, randomAccelerator: 'Ctrl+Alt+P' } }),
    },
  });
  assert.equal((await env.store.renameCategory('c-b', 'Portes')).ok, true);
  assert.deepEqual(env.writes(), [{ guildId: '111', method: 'PATCH', path: '/overlay/soundboard/categories/c-b', body: { name: 'Portes' } }]);
  assert.equal(categoryOf(env.store, 'c-b').name, 'Portes du fond');
  assert.equal(categoryOf(env.store, 'c-b').randomAccelerator, 'Ctrl+Alt+P');
  assert.deepEqual(env.events, ['data']);
  env.routes.set('PATCH /overlay/soundboard/categories/c-b', () => ({ category: { id: 'c-m', name: 'Autre', randomAccelerator: null } }));
  assert.equal((await env.store.renameCategory('c-b', 'Portes 3')).ok, true);
  assert.equal(categoryOf(env.store, 'c-b').name, 'Portes 3');
  assert.equal(categoryOf(env.store, 'c-b').randomAccelerator, 'Ctrl+Alt+P');
  assert.equal(categoryOf(env.store, 'c-m').name, 'Mèmes');
});

test('a sound already there is refused with its own code and message', async () => {
  const env = await loaded();
  const twice = await env.store.addSound('s-boom', 'c-b');
  assert.equal(twice.code, 'already_added');
  assert.match(twice.message, /déjà/);
  assert.equal(env.calls.length, 0);
});

test('an added sound goes to the category asked for when the answer omits it, unsorted when that category is unknown', async () => {
  const added = (itemId) => ({ entry: { itemId, position: 9, volume: 100, accelerator: null, item: { title: 'Nouveau', kind: 'audio', durationSec: 1, favorite: false } } });
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/v-1': () => added('v-1'),
      'PUT /overlay/soundboard/entries/v-2': () => added('v-2'),
    },
  });
  assert.equal((await env.store.addSound('v-1', 'c-b')).ok, true);
  assert.equal(entryOf(env.store, 'v-1').categoryId, 'c-b');
  assert.equal((await env.store.addSound('v-2', 'c-ghost')).ok, true);
  assert.equal(entryOf(env.store, 'v-2').categoryId, null);
  assert.deepEqual(env.events, ['data', 'data']);
  assert.equal(env.gets().length, 0);
});

test('an add answered about another sound re-reads instead of adding it', async () => {
  const env = await loaded({
    routes: {
      'PUT /overlay/soundboard/entries/v-1': () => ({ entry: { itemId: 'v-other', categoryId: null, position: 3, volume: 100, accelerator: null, item: { title: 'Autre' } } }),
    },
  });
  assert.equal((await env.store.addSound('v-1')).ok, true);
  assert.equal(entryOf(env.store, 'v-other'), undefined);
  assert.equal(env.gets().length, 1);
});

test('removing a sound that is not there sends nothing', async () => {
  const env = await loaded();
  assert.deepEqual(await env.store.removeSound('ghost'), { ok: true });
  assert.deepEqual(env.calls, []);
  assert.deepEqual(env.events, []);
  assert.deepEqual(itemIds(env.store), ['s-boom', 's-bruh', 's-door']);
});

test('a removal repaints at once, and again when the server refuses it', async () => {
  const env = await loaded({ routes: { 'DELETE /overlay/soundboard/entries/s-boom': httpError(503, 'unavailable') } });
  assert.equal((await env.store.removeSound('s-bruh')).ok, true);
  assert.deepEqual(env.events, ['data']);
  env.events.length = 0;
  assert.equal((await env.store.removeSound('s-boom')).ok, false);
  assert.deepEqual(env.events, ['data', 'data']);
});

test('a refused removal never doubles a sound that a re-read brought back', async () => {
  const removal = held();
  const env = await loaded({ routes: { 'DELETE /overlay/soundboard/entries/s-bruh': removal.route } });
  const pending = env.store.removeSound('s-bruh');
  assert.ok(await sent(removal));
  // A soundboard.changed re-read lands while the removal runs.
  await env.store.load('111');
  removal.reject(httpError(503, 'unavailable'));
  assert.equal((await pending).ok, false);
  assert.deepEqual(itemIds(env.store), ['s-boom', 's-bruh', 's-door']);
});

test('a bad category name is refused with its code, without a request', async () => {
  const env = await loaded();
  for (const result of [await env.store.createCategory('   '), await env.store.renameCategory('c-m', '')]) {
    assert.equal(result.ok, false);
    assert.equal(result.code, 'invalid_name');
    assert.ok(result.message);
  }
  assert.deepEqual(env.calls, []);
});

test('a created category repaints once; a creation answered without a usable category re-reads', async () => {
  const env = await loaded({
    routes: { 'POST /overlay/soundboard/categories': (body) => ({ category: { id: 'c-new', name: body.name, position: 2, randomAccelerator: null } }) },
  });
  assert.equal((await env.store.createCategory('Ambiances')).ok, true);
  assert.deepEqual(env.events, ['data']);
  for (const answer of [{}, { category: { name: 'Sans id' } }, null]) {
    const other = await loaded({ routes: { 'POST /overlay/soundboard/categories': () => answer } });
    assert.deepEqual(await other.store.createCategory('Sans id'), { ok: true }, JSON.stringify(answer));
    assert.equal(other.gets().length, 1, JSON.stringify(answer));
    assert.deepEqual(other.store.soundboard.categories.map((category) => category.id), ['c-m', 'c-b']);
  }
});

test('deleting an unknown category sends nothing; deleting one keeps the sounds of the others', async () => {
  const env = await loaded();
  assert.deepEqual(await env.store.deleteCategory('c-ghost'), { ok: true });
  assert.deepEqual(env.calls, []);
  assert.deepEqual(env.events, []);
  assert.equal((await env.store.deleteCategory('c-m')).ok, true);
  assert.equal(entryOf(env.store, 's-door').categoryId, 'c-b');
  assert.deepEqual(env.events, ['data']);
});

test('a category dropped on its own place sends nothing; a real move repaints once', async () => {
  const env = await loaded();
  for (const [categoryId, beforeCategoryId] of [['c-m', 'c-b'], ['c-b', null], ['c-ghost', null]]) {
    assert.deepEqual(await env.store.moveCategory(categoryId, beforeCategoryId), { ok: true }, categoryId);
  }
  assert.deepEqual(env.calls, []);
  assert.deepEqual(env.events, []);
  assert.equal((await env.store.moveCategory('c-b', 'c-m')).ok, true);
  assert.deepEqual(env.events, ['data']);
  env.events.length = 0;
  assert.equal((await env.store.moveEntry('s-bruh', { categoryId: 'c-m', beforeItemId: 's-boom' })).ok, true);
  assert.deepEqual(env.events, ['data']);
});

test('a favorite flips at once, and a server that agrees repaints nothing more', async () => {
  const put = held();
  const env = await loaded({ routes: { 'PUT /overlay/media-board/items/s-bruh/favorite': put.route } });
  const pending = env.store.toggleFavorite('s-bruh');
  assert.ok(await sent(put));
  assert.equal(entryOf(env.store, 's-bruh').item.favorite, true);
  assert.deepEqual(env.events, ['data']);
  put.resolve({ favorite: true });
  assert.deepEqual(await pending, { ok: true, favorite: true });
  assert.deepEqual(env.events, ['data']);
});

test("the server's favorite wins over the local flip", async () => {
  const env = await loaded({ routes: { 'PUT /overlay/media-board/items/s-bruh/favorite': () => ({ favorite: false }) } });
  assert.deepEqual(await env.store.toggleFavorite('s-bruh'), { ok: true, favorite: false });
  assert.equal(entryOf(env.store, 's-bruh').item.favorite, false);
  assert.deepEqual(env.events, ['data', 'data']);
});

test('a favorite answer without a usable value keeps the flip', async () => {
  for (const answer of [{}, null, { favorite: 'yes' }]) {
    const env = await loaded({ routes: { 'PUT /overlay/media-board/items/s-bruh/favorite': () => answer } });
    assert.deepEqual(await env.store.toggleFavorite('s-bruh'), { ok: true, favorite: true }, JSON.stringify(answer));
    assert.equal(entryOf(env.store, 's-bruh').item.favorite, true, JSON.stringify(answer));
  }
});

test('a refused favorite repaints the old value', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/media-board/items/s-boom/favorite': httpError(503, 'unavailable') } });
  assert.equal((await env.store.toggleFavorite('s-boom')).ok, false);
  assert.equal(entryOf(env.store, 's-boom').item.favorite, true);
  assert.deepEqual(env.events, ['data', 'data']);
});

test('an unknown transport action is refused without a command', async () => {
  const env = await loaded();
  const result = await env.store.transport('rewind');
  assert.equal(result.ok, false);
  assert.equal(result.code, 'unknown_action');
  assert.ok(result.message);
  assert.deepEqual(env.commands, []);
});

test('a realtime read that fails keeps what the shell pushed before', async () => {
  const env = await loaded({
    commands: {
      soundboard_playback_get: new Error('unknown command'),
      soundboard_cache_get: new Error('unknown command'),
      shortcut_conflicts_get: new Error('unknown command'),
    },
  });
  const playing = [{ itemId: 's-boom', positionMs: 0, durationMs: 1000, paused: false }];
  const conflicts = [{ accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' }];
  env.store.applyPlayback({ playing, mode: 'overlap' });
  env.store.applyCache({ items: { 's-boom': 'ready' } });
  env.store.applyConflicts(conflicts);
  env.events.length = 0;
  await env.store.refreshRealtime();
  assert.deepEqual(env.store.playback, { playing, mode: 'overlap' });
  assert.deepEqual(env.store.cache, { items: { 's-boom': 'ready' } });
  assert.deepEqual(env.store.conflicts, conflicts);
  assert.deepEqual(env.events, []);
});

test('engine pushes of an unknown shape fall back to the defaults', () => {
  const env = harness();
  env.store.applyPlayback({ playing: [], mode: 'overlap' });
  env.store.applyPlayback({ playing: [], mode: 'cut' });
  assert.equal(env.store.playback.mode, 'cut');
  env.store.applyPlayback({ playing: [], mode: 'overlap' });
  env.store.applyPlayback({ playing: [], mode: 'shuffle' });
  assert.equal(env.store.playback.mode, 'cut');
  env.store.applyCache({ items: 'ready' });
  assert.deepEqual(env.store.cache, { items: {} });
  env.store.applyConflicts({ source: 'soundboard_sound' });
  assert.deepEqual(env.store.conflicts, []);
});

test('a write is refused for a device without member, and before the first read lands', async () => {
  const guest = harness({ context: { role: 'guest' } });
  assert.deepEqual(await guest.store.setVolume('s-boom', 10), { ok: false, code: 'member_required', message: ERROR_MESSAGES.member_required });
  const read = held();
  const env = harness({ routes: { 'GET /overlay/soundboard': read.route } });
  const before = await env.store.removeSound('s-boom');
  assert.equal(before.code, 'not_loaded');
  assert.ok(before.message);
  const loading = env.store.ensureLoaded();
  const during = await env.store.removeSound('s-boom');
  assert.equal(during.code, 'not_loaded');
  assert.ok(during.message);
  assert.equal(env.writes().length, 0);
  read.resolve(soundboardBody('111'));
  await loading;
  assert.equal((await env.store.removeSound('s-boom')).ok, true);
});

test('a read-only refusal repaints the tab even when the write guessed nothing', async () => {
  const env = await loaded({ routes: { 'PUT /overlay/soundboard/entries/s-boom': httpError(403, 'read_only_session') } });
  const result = await env.store.setShortcut('s-boom', null);
  assert.equal(result.code, 'read_only_session');
  assert.deepEqual(env.events, ['data']);
  assert.equal(env.store.access(), 'readonly');
});

test('every write that lands after a guild switch reports it and leaves the new guild alone', async () => {
  const cases = [
    {
      name: 'volume',
      route: 'PUT /overlay/soundboard/entries/s-door',
      run: (store) => store.setVolume('s-door', 30),
      answer: { entry: sound('s-door', 'c-b', 2, { volume: 30 }) },
    },
    {
      name: 'shortcut',
      route: 'PUT /overlay/soundboard/entries/s-door',
      run: (store) => store.setShortcut('s-door', 'Ctrl+7'),
      answer: { entry: sound('s-door', 'c-b', 2, { accelerator: 'Ctrl+7' }) },
    },
    {
      name: 'category shortcut',
      route: 'PATCH /overlay/soundboard/categories/c-m',
      run: (store) => store.setCategoryShortcut('c-m', 'Ctrl+Alt+X'),
      answer: { category: { id: 'c-m', name: 'Mèmes', position: 0, randomAccelerator: 'Ctrl+Alt+X' } },
    },
    {
      name: 'add',
      route: 'PUT /overlay/soundboard/entries/v-1',
      run: (store) => store.addSound('v-1', 'c-m'),
      answer: { entry: { itemId: 'v-1', categoryId: 'c-m', position: 3, volume: 100, accelerator: null, item: { title: 'Nouveau', kind: 'audio', durationSec: 1, favorite: false } } },
    },
    { name: 'remove', route: 'DELETE /overlay/soundboard/entries/s-bruh', run: (store) => store.removeSound('s-bruh'), answer: { itemId: 's-bruh', deleted: true } },
    {
      name: 'create category',
      route: 'POST /overlay/soundboard/categories',
      run: (store) => store.createCategory('Ambiances'),
      answer: { category: { id: 'c-new', name: 'Ambiances', position: 2, randomAccelerator: null } },
    },
    {
      name: 'rename category',
      route: 'PATCH /overlay/soundboard/categories/c-m',
      run: (store) => store.renameCategory('c-m', 'Drôles'),
      answer: { category: { id: 'c-m', name: 'Drôles', position: 0, randomAccelerator: 'Ctrl+Alt+M' } },
    },
    { name: 'delete category', route: 'DELETE /overlay/soundboard/categories/c-m', run: (store) => store.deleteCategory('c-m'), answer: { categoryId: 'c-m', deleted: true } },
    {
      name: 'move sound',
      route: 'PUT /overlay/soundboard/order',
      run: (store) => store.moveEntry('s-bruh', { categoryId: 'c-m', beforeItemId: 's-boom' }),
      answer: { updated: true },
    },
    { name: 'move category', route: 'PUT /overlay/soundboard/order', run: (store) => store.moveCategory('c-b', 'c-m'), answer: { updated: true } },
    { name: 'favorite', route: 'PUT /overlay/media-board/items/s-door/favorite', run: (store) => store.toggleFavorite('s-door'), answer: { favorite: false } },
  ];
  for (const write of cases) {
    for (const outcome of ['answered', 'refused']) {
      const label = `${write.name} ${outcome}`;
      const request = held();
      const env = await loaded({
        routes: {
          [write.route]: request.route,
          'GET /overlay/soundboard': (_body, guildId) => (guildId === '222' ? otherGuildBody() : soundboardBody(guildId)),
        },
        commands: { soundboard_check_accelerator: { ok: true } },
      });
      const pending = write.run(env.store);
      assert.ok(await sent(request), `${label}: the request was sent`);
      env.context.guildId = '222';
      await env.store.ensureLoaded();
      const shown = structuredClone(env.store.soundboard);
      env.calls.length = 0;
      env.events.length = 0;
      if (outcome === 'answered') {
        request.resolve(write.answer);
      } else {
        request.reject(httpError(403, 'read_only_session'));
      }
      assert.deepEqual(await pending, GUILD_LEFT, label);
      assert.equal(env.store.guildId, '222', label);
      assert.deepEqual(env.store.soundboard, shown, label);
      assert.deepEqual(env.events, [], label);
      assert.deepEqual(env.calls, [], label);
      assert.equal(env.store.access(), 'full', label);
    }
  }
});
