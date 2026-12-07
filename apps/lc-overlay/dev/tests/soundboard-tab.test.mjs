// Soundboard tab — where the rest of the board window meets it.
//
// What this file protects, over the real header (views/header.js), view
// router (views/view.js) and board (views/board.js), with the shell
// (`guild_api`, the soundboard commands, the `overlay://…` events) replaced
// by a recorder:
//  - the Soundboard tab sits right after Board; its badge counts the
//    soundboard shortcuts that do not work on this computer, in the warning
//    colour, with an accessible name that says so (singular and plural); no
//    badge when none is lost, and the queue badge keeps its plain colour;
//  - a push of `overlay://shortcut-conflicts` repaints the badge, a
//    soundboard change does not repaint the header;
//  - the router shows the soundboard on its tab, and a soundboard change
//    repaints the view only while that tab is shown;
//  - the board's card menu offers "Ajouter à ma soundboard" for an audio or
//    a video the member does not have yet (not for an image, a sound already
//    there, or a guest), and adds it under the name the board gives it.
//
// The modules run for real over helpers/fake-editor-dom.mjs.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
after(() => dom.restore());

// --- The shell -----------------------------------------------------------

const callbacks = new Map();
const listeners = new Map();
let nextCallback = 1;
const calls = [];

function soundboardBody() {
  return {
    guildId: '111',
    categories: [{ id: 'c-m', name: 'Mèmes', position: 0, randomAccelerator: 'Ctrl+Alt+M' }],
    entries: [
      {
        itemId: 's-boom',
        categoryId: 'c-m',
        position: 0,
        volume: 100,
        accelerator: 'Ctrl+1',
        item: { title: 'Vine boom', kind: 'audio', assetId: 'a-s-boom', durationSec: 3, processing: false, favorite: false },
      },
    ],
    limits: { entries: 500, categories: 50 },
  };
}

async function guildApi(payload) {
  calls.push({ method: payload.method, path: payload.path, body: payload.body });
  if (payload.method === 'GET' && payload.path === '/overlay/soundboard') {
    return { ok: true, status: 200, body: soundboardBody() };
  }
  if (payload.method === 'PUT' && payload.path.startsWith('/overlay/soundboard/entries/')) {
    const itemId = decodeURIComponent(payload.path.split('/').pop());
    return {
      ok: true,
      status: 200,
      body: { entry: { itemId, categoryId: null, position: 1, volume: 100, accelerator: null, item: { title: '', kind: 'video' } } },
    };
  }
  return { ok: true, status: 200, body: {} };
}

window.__TAURI_INTERNALS__ = {
  transformCallback(callback) {
    const id = nextCallback++;
    callbacks.set(id, callback);
    return id;
  },
  async invoke(command, args) {
    if (command === 'plugin:event|listen') {
      listeners.set(args.event, (listeners.get(args.event) || []).concat(args.handler));
      return args.handler;
    }
    const payload = (args && args.payload) || {};
    if (command === 'guild_api') {
      return guildApi(payload);
    }
    if (command === 'soundboard_playback_get') {
      return { playing: [], mode: 'cut' };
    }
    if (command === 'soundboard_cache_get') {
      return { items: {} };
    }
    if (command === 'shortcut_conflicts_get') {
      return [];
    }
    return null;
  },
};

function emit(event, payload) {
  for (const id of listeners.get(event) || []) {
    callbacks.get(id)({ event, payload });
  }
}

// --- The window ------------------------------------------------------------

const { state } = await import('../../web/app/core/state.js');
const soundboard = await import('../../web/app/views/soundboard.js');
const { renderHeader, setTab } = await import('../../web/app/views/header.js');
const { renderView } = await import('../../web/app/views/view.js');

const headerRoot = document.createElement('header');
headerRoot.setAttribute('id', 'header');
const viewRoot = document.createElement('main');
viewRoot.setAttribute('id', 'view');

const settle = async () => {
  for (let index = 0; index < 5; index += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
};

// A soundboard change is read again after a short debounce (reloadSoon).
async function soundboardChanged() {
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settle();
}

const LOST_SOUND = { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' };
const LOST_RANDOM = { accelerator: 'Ctrl+Alt+M', source: 'soundboard_category', categoryId: 'c-m', reason: 'conflict', winner: 'shortcut' };
// A board shortcut also carries an itemId: it is not a soundboard one.
const LOST_BOARD = { accelerator: 'F9', source: 'media_binding', itemId: 'a-2', reason: 'conflict' };

function setGuild({ role = 'member', guestMode = false, tab = 'board' } = {}) {
  state.guilds = [
    {
      membership: { guildId: '111', guildName: 'Les Sardines', role, guestMode, muted: false },
      connection: { status: 'connected', sessionMode: 'normal' },
      statusLabel: 'Connecté',
    },
  ];
  state.activeGuildId = '111';
  state.page = 'guild';
  state.tab = tab;
  state.info = null;
  state.queue = { playing: null, pending: [], at: 0 };
  state.queueLoaded = true;
  state.items = [
    { id: 's-boom', title: 'Vine boom', media: { kind: 'audio', durationSec: 3 }, createdAt: '2026-12-01T10:00:00Z' },
    { id: 'a-2', title: 'Sad violin', media: { kind: 'audio', durationSec: 9 }, createdAt: '2026-12-01T10:00:00Z' },
    {
      id: 'v-1',
      title: '',
      media: { kind: 'video', durationSec: 6, sourceUrl: 'https://www.tiktok.com/@chat/video/1' },
      createdAt: '2026-12-01T10:00:00Z',
    },
    { id: 'i-1', title: 'Stonks', media: { kind: 'image', durationSec: null }, createdAt: '2026-12-01T10:00:00Z' },
  ];
  state.itemsLoaded = true;
}

function tabs() {
  return headerRoot.querySelectorAll('.tab').map((node) => ({
    count: node.querySelector('.count'),
    name: node.getAttribute('aria-label'),
    title: node.getAttribute('title'),
    node,
  }));
}

const tab = (label) => tabs().find((entry) => entry.node.textContent.startsWith(label));

function menuButtons() {
  const menu = document.body.querySelector('.ctx-menu');
  return menu ? menu.querySelectorAll('button').map((node) => ({ label: node.textContent, node })) : [];
}

function openMenu(itemId) {
  const card = viewRoot.querySelector(`.card[data-item-id="${itemId}"]`);
  assert.ok(card, `card ${itemId} on the board`);
  card.dispatch('contextmenu', { clientX: 10, clientY: 10 });
  return menuButtons().map((entry) => entry.label);
}

beforeEach(async () => {
  calls.length = 0;
  document.body.replaceChildren();
  const dialogRoot = document.createElement('div');
  dialogRoot.setAttribute('id', 'dialog-root');
  document.body.append(dialogRoot, headerRoot, viewRoot);
  soundboard.resetSoundboardForTests();
  setGuild();
});

// --- Header -----------------------------------------------------------------

test('the Soundboard tab follows Board and counts the shortcuts lost here', async () => {
  renderHeader();
  const order = headerRoot.querySelectorAll('.tab').map((node) => node.textContent);
  assert.deepEqual(order.slice(0, 3), ['Board', 'Soundboard', 'File d’attente']);
  // Nothing lost: no badge, no extra name.
  assert.equal(tab('Soundboard').count, null);
  assert.equal(tab('Soundboard').name, null);
  assert.equal(tab('Soundboard').title, null);

  emit('overlay://shortcut-conflicts', [LOST_SOUND, LOST_BOARD]);
  await settle();
  assert.equal(tab('Soundboard').count.textContent, '1');
  assert.ok(tab('Soundboard').count.classList.contains('is-warning'), 'the badge has the warning colour');
  assert.equal(tab('Soundboard').name, 'Soundboard (1 raccourci inactif)');
  assert.equal(tab('Soundboard').title, 'Soundboard (1 raccourci inactif)');

  emit('overlay://shortcut-conflicts', [LOST_SOUND, LOST_RANDOM, LOST_BOARD]);
  await settle();
  assert.equal(tab('Soundboard').count.textContent, '2');
  assert.equal(tab('Soundboard').name, 'Soundboard (2 raccourcis inactifs)');

  emit('overlay://shortcut-conflicts', []);
  await settle();
  assert.equal(tab('Soundboard').count, null);
});

test('the queue badge keeps its own colour', () => {
  state.queue = { playing: null, pending: [{ id: 'q1' }, { id: 'q2' }], at: 0 };
  renderHeader();
  const count = tab('File d’attente').count;
  assert.equal(count.textContent, '2');
  assert.equal(count.className, 'count');
});

test('a guest’s Soundboard tab carries no badge', async () => {
  setGuild({ role: 'guest', guestMode: true });
  renderHeader();
  emit('overlay://shortcut-conflicts', [LOST_SOUND, LOST_RANDOM]);
  await settle();
  assert.ok(tab('Soundboard'), 'the tab stays, with its explanation');
  assert.equal(tab('Soundboard').count, null);
});

test('a soundboard change does not repaint the header', async () => {
  renderHeader();
  setTab('soundboard');
  await settle();
  const painted = headerRoot.children[0];
  await soundboardChanged();
  assert.ok(calls.filter((call) => call.method === 'GET').length >= 2, 'the soundboard was read again');
  assert.equal(headerRoot.children[0], painted);
});

// --- Router -------------------------------------------------------------------

test('the Soundboard tab shows the soundboard, and its changes repaint it there only', async () => {
  setTab('soundboard');
  await settle();
  assert.ok(viewRoot.querySelector('.soundboard'), 'the soundboard is in the view');
  assert.equal(tab('Soundboard').node.getAttribute('aria-selected'), 'true');
  const first = viewRoot.children[0];
  await soundboardChanged();
  assert.notEqual(viewRoot.children[0], first, 'a change repaints the open tab');
  assert.ok(viewRoot.querySelector('.soundboard'));

  setTab('board');
  await settle();
  assert.equal(viewRoot.querySelector('.soundboard'), null);
  const board = viewRoot.children[0];
  await soundboardChanged();
  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  assert.equal(viewRoot.children[0], board, 'the board is not repainted for the soundboard');

  // The settings page of the window, with the Soundboard tab still chosen
  // underneath: not repainted either.
  setTab('soundboard');
  await settle();
  state.page = 'settings';
  renderView();
  const settings = viewRoot.children[0];
  await soundboardChanged();
  assert.equal(viewRoot.children[0], settings, 'the settings page is not repainted for the soundboard');
  state.page = 'guild';
});

test('without a guild, a soundboard push leaves the view alone', async () => {
  state.activeGuildId = null;
  state.tab = 'soundboard';
  renderView();
  const painted = viewRoot.children[0];
  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  assert.equal(viewRoot.children[0], painted);
});

// --- Board card menu -------------------------------------------------------------

test('the card menu adds an audio or a video to the soundboard, under its board name', async () => {
  // Read the soundboard first: s-boom is already one of its sounds.
  setTab('soundboard');
  await settle();
  setTab('board');
  await settle();
  assert.ok(openMenu('a-2').includes('Ajouter à ma soundboard'), 'an audio can be added');
  assert.ok(!openMenu('i-1').includes('Ajouter à ma soundboard'), 'an image cannot');
  assert.ok(!openMenu('s-boom').includes('Ajouter à ma soundboard'), 'a sound already there is not offered again');

  openMenu('v-1');
  const add = menuButtons().find((entry) => entry.label === 'Ajouter à ma soundboard').node;
  assert.equal(add.firstElementChild.tagName, 'SVG', 'the entry has its icon');
  add.click();
  await settle();
  const put = calls.find((call) => call.method === 'PUT');
  assert.deepEqual(put, {
    method: 'PUT',
    path: '/overlay/soundboard/entries/v-1',
    body: { categoryId: null, volume: 100, accelerator: null },
  });
  // The untitled video keeps the name the board shows for it.
  assert.ok(
    dom.toasts().some((entry) => entry.message === '« tiktok.com » ajouté à ta soundboard.'),
    JSON.stringify(dom.toasts()),
  );
});

test('a guest’s card menu offers no soundboard', async () => {
  setGuild({ role: 'guest', guestMode: true });
  renderView();
  await settle();
  assert.ok(!openMenu('a-2').includes('Ajouter à ma soundboard'));
});
