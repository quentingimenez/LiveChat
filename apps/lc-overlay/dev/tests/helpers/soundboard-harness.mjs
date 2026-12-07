// Shared harness of the soundboard view tests (soundboard-view, -drawer,
// -dialogs, -states): views/soundboard.js runs for real over
// helpers/fake-editor-dom.mjs, and a recorder stands in for the shell
// (`guild_api`, the engine and shortcut commands, the `overlay://…` events).
//
// Each test file runs in its own process, so each gets its own harness and
// its own module state. Call `createSoundboardHarness()` once at the top of
// the file, `harness.reset()` in `beforeEach`, `harness.dom.restore()` in
// `after`.

import { installFakeEditorDom } from './fake-editor-dom.mjs';

// The member's soundboard as the server returns it (§7.7 of
// docs/rust/server-overlay.md): two categories, three sorted sounds and one
// without a category.
export function soundboardBody() {
  const sound = (itemId, categoryId, position, title, extra = {}) => ({
    itemId,
    categoryId,
    position,
    volume: extra.volume ?? 100,
    accelerator: extra.accelerator ?? null,
    item: {
      title,
      kind: extra.kind ?? 'audio',
      assetId: `a-${itemId}`,
      durationSec: extra.durationSec ?? 2,
      processing: false,
      mediaUrl: null,
      mediaUrlExpiresAt: null,
      artwork: extra.artwork ?? null,
      favorite: Boolean(extra.favorite),
    },
  });
  return {
    guildId: '111',
    categories: [
      { id: 'c-m', name: 'Mèmes', position: 0, randomAccelerator: 'Ctrl+Alt+M' },
      { id: 'c-b', name: 'Bruitages', position: 1, randomAccelerator: null },
    ],
    entries: [
      sound('s-boom', 'c-m', 0, 'Vine boom', { volume: 80, accelerator: 'Ctrl+1', favorite: true, durationSec: 3 }),
      sound('s-bruh', 'c-m', 1, 'Bruh', { durationSec: 1 }),
      sound('s-door', 'c-b', 2, 'Porte qui grince', { durationSec: 4 }),
      sound('s-loose', null, 3, 'Éclat de rire', { kind: 'video' }),
    ],
    limits: { entries: 500, categories: 50 },
  };
}

export function httpError(status, code) {
  return { ok: false, status, body: { error: code } };
}

export const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

export async function settleMany(times = 5) {
  for (let index = 0; index < times; index += 1) {
    await settle();
  }
}

// The board media of guild 111: one already in the soundboard, a video and
// an audio that are not, and an image (never a sound).
export function boardItems() {
  return [
    { id: 's-boom', title: 'Vine boom', media: { kind: 'audio', durationSec: 3 } },
    { id: 'v-1', title: 'Chat qui tombe', media: { kind: 'video', durationSec: 6 } },
    { id: 'i-1', title: 'Stonks', media: { kind: 'image', durationSec: null } },
    { id: 'a-2', title: 'Sad violin', media: { kind: 'audio', durationSec: 9 } },
  ];
}

export async function createSoundboardHarness() {
  const dom = installFakeEditorDom();

  const callbacks = new Map();
  const listeners = new Map();
  let nextCallback = 1;
  const shell = {
    calls: [],
    commands: [],
    routes: new Map(),
    answers: new Map(),
    // The soundboard GET answers with this (a function of nothing).
    body: soundboardBody,
  };

  async function guildApi(payload) {
    shell.calls.push({ method: payload.method, path: payload.path, body: payload.body });
    const key = `${payload.method} ${payload.path}`;
    if (shell.routes.has(key)) {
      const answer = shell.routes.get(key);
      return typeof answer === 'function' ? answer(payload.body) : answer;
    }
    if (key === 'GET /overlay/soundboard') {
      return { ok: true, status: 200, body: shell.body() };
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
      shell.commands.push({ name: command, payload });
      if (shell.answers.has(command)) {
        const answer = shell.answers.get(command);
        const value = typeof answer === 'function' ? answer(payload) : answer;
        if (value instanceof Error || typeof value === 'string') {
          throw value;
        }
        return value;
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

  const { state } = await import('../../../web/app/core/state.js');
  const view = await import('../../../web/app/views/soundboard.js');

  const viewRoot = document.createElement('div');
  viewRoot.setAttribute('id', 'view');

  function mount() {
    viewRoot.replaceChildren(view.renderSoundboard());
  }
  view.subscribeSoundboard(() => mount());

  function setGuild({ role = 'member', guestMode = false, sessionMode = 'normal', items = boardItems() } = {}) {
    state.guilds = [
      {
        membership: { guildId: '111', guildName: 'Les Sardines', role, guestMode, muted: false },
        connection: { status: 'connected', sessionMode },
      },
    ];
    state.activeGuildId = '111';
    state.page = 'guild';
    state.tab = 'soundboard';
    state.info = null;
    state.items = items;
  }

  async function open(options) {
    setGuild(options);
    view.resetSoundboardForTests();
    mount();
    await settleMany(5);
  }

  function reset() {
    shell.calls.length = 0;
    shell.commands.length = 0;
    shell.routes.clear();
    shell.answers.clear();
    shell.body = soundboardBody;
    document.body.replaceChildren();
    const dialogRoot = document.createElement('div');
    dialogRoot.setAttribute('id', 'dialog-root');
    document.body.append(dialogRoot, viewRoot);
    document.activeElement = null;
  }

  const dialogRoot = () => document.getElementById('dialog-root');

  return {
    dom,
    shell,
    emit,
    state,
    view,
    viewRoot,
    mount,
    setGuild,
    open,
    reset,
    settle,
    settleMany,
    dialogRoot,
    pads: () => viewRoot.querySelectorAll('.sb-pad'),
    pad: (itemId) => viewRoot.querySelector(`.sb-pad[data-item-id="${itemId}"]`),
    section: (categoryId) => viewRoot.querySelector(`.sb-section[data-category-id="${categoryId}"]`),
    // The fake DOM matches compound selectors only: descend one step at a time.
    drawerPart: (selector) => {
      const drawer = viewRoot.querySelector('.sb-drawer');
      return drawer ? drawer.querySelector(selector) : null;
    },
    writes: () => shell.calls.filter((call) => call.method !== 'GET'),
    toastMessages: () => dom.toasts().map((entry) => entry.message),
    // The toasts as `{ message, error }`.
    toasts: () => dom.toasts(),
    // The open context menu's entries, by label.
    menuItems: () => {
      const menu = document.body.querySelector('.ctx-menu');
      return menu ? menu.querySelectorAll('button').map((node) => ({ label: node.textContent, node })) : [];
    },
  };
}
