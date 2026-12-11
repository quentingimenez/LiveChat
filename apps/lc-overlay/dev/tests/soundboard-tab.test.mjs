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
//  - the microphone state of the tab's banner (`mic_setup_status`) is read
//    again each time the tab shows (another tab, another guild or the
//    settings page and back), never at a repaint of the tab: Windows may
//    have taken the component off a microphone meanwhile;
//  - the window of a sound lives outside the view: the router closes it
//    whenever the soundboard stops being what is shown (another tab, the
//    settings page, no guild);
//  - the board's card menu has no soundboard entry: every board media with a
//    sound is in the soundboard already.
//
// The modules run for real over helpers/fake-editor-dom.mjs.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom({ animations: true });
after(() => dom.restore());

// --- The shell -----------------------------------------------------------

const callbacks = new Map();
const listeners = new Map();
let nextCallback = 1;
const calls = [];
// `mic_setup_status`: what it answers, and how many times it was asked.
const mic = { view: null, reads: 0 };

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
    limits: { categories: 50 },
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
    if (command === 'mic_setup_status') {
      mic.reads += 1;
      return mic.view;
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
    {
      membership: { guildId: '222', guildName: 'Les Thons', role, guestMode, muted: false },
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

test('the window of a sound closes when the soundboard stops being shown', async () => {
  const windows = () => document.body.querySelectorAll('.hp-page');
  const leave = {
    'another tab': () => setTab('board'),
    'the settings page': () => {
      state.page = 'settings';
      renderView();
    },
    'no guild': () => {
      state.activeGuildId = null;
      renderView();
    },
  };
  for (const [name, go] of Object.entries(leave)) {
    setGuild({ tab: 'soundboard' });
    renderView();
    await settle();
    viewRoot.querySelector('.sb-pad[data-item-id="s-boom"]').querySelector('.sb-pad-more').click();
    await settle();
    assert.equal(windows().length, 1, `${name}: the window is open`);
    go();
    for (let tries = 0; tries < 400 && windows().length > 0; tries += 1) {
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    assert.equal(windows().length, 0, `${name}: the window is gone`);
  }
});

test('repainting the soundboard keeps the window of a sound open', async () => {
  setTab('soundboard');
  await settle();
  viewRoot.querySelector('.sb-pad[data-item-id="s-boom"]').querySelector('.sb-pad-more').click();
  await settle();
  await soundboardChanged();
  assert.equal(document.body.querySelectorAll('.hp-page').length, 1);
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

test('the card menu has no soundboard entry: every board sound is in the soundboard already', async () => {
  setTab('soundboard');
  await settle();
  setTab('board');
  await settle();
  for (const id of ['a-2', 'i-1', 's-boom', 'v-1']) {
    const labels = openMenu(id);
    assert.ok(!labels.some((label) => /soundboard/i.test(label)), `${id}: ${labels.join(' | ')}`);
  }
  assert.equal(calls.filter((call) => call.method !== 'GET').length, 0);

  setGuild({ role: 'guest', guestMode: true });
  renderView();
  await settle();
  assert.ok(!openMenu('a-2').some((label) => /soundboard/i.test(label)));
});

// --- Microphone banner ------------------------------------------------------

const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';

// The shell's view: the component on the MV7, or taken off by Windows.
function micState(equipped) {
  return {
    available: true,
    unavailableReason: null,
    bundledVersion: 2,
    installed: true,
    installedVersion: 2,
    disabled: false,
    needsRepair: !equipped,
    orphan: false,
    devices: [{ id: MV7, name: 'Shure MV7', default: true, equipped, lost: !equipped, unplugged: false, disabled: false }],
    maxMicrophones: 4,
  };
}

const micBanner = () => viewRoot.querySelector('.sb-mic');

test('the microphone state is read again each time the Soundboard tab shows, never at a repaint', async () => {
  mic.view = micState(true);
  setTab('soundboard');
  await settle();
  assert.equal(micBanner(), null, 'the component is on the MV7');
  let reads = mic.reads;
  await soundboardChanged();
  assert.equal(mic.reads, reads, 'a repaint of the tab reads the state again');

  const ways = {
    'another tab': [() => setTab('board'), () => setTab('soundboard')],
    'another guild': [
      () => {
        state.activeGuildId = '222';
        renderView();
      },
      () => {
        state.activeGuildId = '111';
        renderView();
      },
    ],
    'the settings page': [
      () => {
        state.page = 'settings';
        renderView();
      },
      () => {
        state.page = 'guild';
        renderView();
      },
    ],
  };
  for (const [name, [leave, back]] of Object.entries(ways)) {
    mic.view = micState(true);
    leave();
    await settle();
    // Windows takes the component off the MV7 while the tab is away.
    mic.view = micState(false);
    reads = mic.reads;
    back();
    await settle();
    assert.ok(mic.reads > reads, `${name}: the state is not read again`);
    assert.ok(micBanner(), `${name}: no banner once Windows took the component off`);
    assert.match(micBanner().textContent, /Aucun micro n’a le composant/, name);
    // And back on: the banner goes at the next display.
    mic.view = micState(true);
    leave();
    await settle();
    back();
    await settle();
    assert.equal(micBanner(), null, `${name}: the banner stays once the component is back`);
  }
});
