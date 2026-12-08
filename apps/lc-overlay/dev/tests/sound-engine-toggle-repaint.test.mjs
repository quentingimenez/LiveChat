// Protects the « Soundboard » settings switches that show or hide other rows
// (« Écouter dans le casque » → « Sortie » and « Volume dans le casque »,
// « Push-to-talk » → « Touche » and « Relâcher après »): the click leaves the
// focus on the switch, and the page used to skip its repaint while a settings
// control had the focus, so the rows only changed after a reload. The real
// settings page is painted in a fake DOM, the switch is clicked with the focus
// on it, and the rows must follow at once, with the focus still on the switch.
// Every other switch keeps the old rule (no repaint under a focused control),
// and a save that lands once the settings are left paints nothing.
//
// Each test file runs in its own process (node --test isolates files), so the
// globals defined here do not leak into the others.

import assert from 'node:assert/strict';
import { test } from 'node:test';

class FakeNode {
  constructor(tag) {
    this.tagName = String(tag).toUpperCase();
    this.children = [];
    this.style = {};
    this.dataset = {};
    this.attributes = {};
    this.listeners = {};
    this.className = '';
    this.textContent = '';
    this.value = '';
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
    this.clientWidth = 0;
    this.isConnected = true;
    this.parentElement = null;
    this.classList = fakeClassList(this);
  }

  get id() {
    return this.attributes.id || '';
  }

  append(...nodes) {
    for (const node of nodes) {
      if (node && typeof node === 'object') {
        node.parentElement = this;
      }
      this.children.push(node);
    }
  }

  prepend(...nodes) {
    for (const node of nodes) {
      if (node && typeof node === 'object') {
        node.parentElement = this;
      }
    }
    this.children.unshift(...nodes);
  }

  appendChild(node) {
    this.append(node);
    return node;
  }

  replaceChildren(...nodes) {
    // Nodes taken out of the page lose the focus, as in a browser.
    if (document.activeElement && document.activeElement.closest('main') === this) {
      document.activeElement = null;
    }
    for (const child of this.children) {
      if (child && typeof child === 'object') {
        child.parentElement = null;
      }
    }
    this.children = [];
    this.append(...nodes);
  }

  insertBefore(node) {
    this.append(node);
  }

  remove() {}

  setAttribute(name, value) {
    this.attributes[name] = value;
    if (name === 'class') {
      this.className = String(value);
    }
  }

  removeAttribute(name) {
    delete this.attributes[name];
  }

  getAttribute(name) {
    return this.attributes[name] ?? null;
  }

  hasAttribute(name) {
    return name in this.attributes;
  }

  addEventListener(type, handler) {
    (this.listeners[type] ||= []).push(handler);
  }

  removeEventListener() {}

  dispatchEvent() {
    return true;
  }

  closest(selector) {
    let node = this;
    while (node) {
      if (node.matches?.(selector)) return node;
      node = node.parentElement;
    }
    return null;
  }

  // Comma lists of `.class`, `#id` and tag names: what the code under test asks.
  matches(selector) {
    return selector.split(',').some((part) => {
      const one = part.trim();
      if (one.startsWith('.')) {
        const name = one.slice(1);
        return this.classList.contains(name) || String(this.className).split(/\s+/).includes(name);
      }
      if (one.startsWith('#')) {
        return this.id === one.slice(1);
      }
      return /^[a-z]+$/i.test(one) && this.tagName === one.toUpperCase();
    });
  }

  querySelectorAll(selector) {
    const found = [];
    const walk = (node) => {
      for (const child of node.children || []) {
        if (child.matches?.(selector)) found.push(child);
        walk(child);
      }
    };
    walk(this);
    return found;
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }

  focus(options) {
    document.activeElement = this;
    document.lastFocusOptions = options;
  }

  blur() {
    if (document.activeElement === this) {
      document.activeElement = null;
    }
  }

  click() {}

  scrollIntoView() {}

  scrollTo() {}

  getBoundingClientRect() {
    return { width: 0, height: 0, top: 0, left: 0 };
  }

  setPointerCapture() {}

  releasePointerCapture() {}

  get firstElementChild() {
    return this.children.find((child) => child instanceof FakeNode) || null;
  }
}

function fakeClassList(node) {
  const names = new Set();
  return {
    add: (...values) => values.forEach((value) => names.add(value)),
    remove: (...values) => values.forEach((value) => names.delete(value)),
    toggle: (value, force) => {
      const on = force === undefined ? !names.has(value) : force;
      if (on) names.add(value);
      else names.delete(value);
      return on;
    },
    contains: (value) => names.has(value) || String(node.className).split(/\s+/).includes(value),
  };
}

const view = new FakeNode('main');
view.className = 'view';

globalThis.window = globalThis;
globalThis.Node = FakeNode;
globalThis.document = {
  getElementById: (id) => (id === 'view' ? view : view.querySelector(`#${id}`) || new FakeNode('div')),
  querySelector: (selector) => (selector.startsWith('#view ') ? view.querySelector(selector.slice(6)) : null),
  querySelectorAll: () => [],
  createElement: (tag) => new FakeNode(tag),
  createElementNS: (namespace, tag) => new FakeNode(tag),
  createTextNode: (text) => {
    const node = new FakeNode('#text');
    node.textContent = String(text);
    return node;
  },
  addEventListener() {},
  removeEventListener() {},
  documentElement: new FakeNode('html'),
  head: new FakeNode('head'),
  body: new FakeNode('body'),
  hasFocus: () => true,
  hidden: false,
  visibilityState: 'visible',
  activeElement: null,
};
globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
globalThis.sessionStorage = globalThis.localStorage;
globalThis.matchMedia = () => ({ matches: false, addEventListener() {}, addListener() {} });
globalThis.requestAnimationFrame = () => 0;
globalThis.cancelAnimationFrame = () => {};
globalThis.ResizeObserver = class {
  observe() {}
  disconnect() {}
};
globalThis.IntersectionObserver = class {
  observe() {}
  disconnect() {}
};
globalThis.MutationObserver = class {
  observe() {}
  disconnect() {}
};
Object.defineProperty(globalThis, 'navigator', {
  configurable: true,
  value: { userAgent: 'node', language: 'fr', languages: ['fr'], clipboard: { writeText: async () => {} } },
});
globalThis.location = { href: 'http://localhost/', reload() {}, search: '' };
globalThis.HTMLElement = class {};
globalThis.CustomEvent = class {
  constructor(type, init) {
    Object.assign(this, init);
    this.type = type;
  }
};
globalThis.Event = class {
  constructor(type, init) {
    Object.assign(this, init);
    this.type = type;
  }
};
globalThis.getComputedStyle = () => ({ paddingLeft: '0', paddingRight: '0', getPropertyValue: () => '' });
globalThis.addEventListener = () => {};
globalThis.removeEventListener = () => {};
globalThis.innerWidth = 1200;
globalThis.innerHeight = 900;
globalThis.fetch = async () => ({ ok: true, json: async () => ({}) });
// The page polls (the replay recorder's state): its timers must not keep this
// process alive once the tests are done.
for (const name of ['setInterval', 'setTimeout']) {
  const real = globalThis[name];
  globalThis[name] = (...args) => {
    const timer = real(...args);
    timer.unref();
    return timer;
  };
}

// The shell: keeps the device settings and merges every `settings_set` patch
// into them, as settings_set does. While `holdSave` is set, the answer waits
// for it to be released.
let deviceSettings = {
  soundboard: { monitor: false, pushToTalk: false },
};
let holdSave = null;
globalThis.__TAURI_INTERNALS__ = {
  transformCallback: () => 0,
  invoke: async (command, args) => {
    if (command === 'settings_get') {
      return deviceSettings;
    }
    if (command === 'settings_set') {
      if (holdSave) {
        await holdSave.promise;
      }
      const patch = args.payload;
      deviceSettings = {
        ...deviceSettings,
        ...patch,
        soundboard: { ...deviceSettings.soundboard, ...(patch.soundboard || {}) },
      };
      return { ok: true, settings: deviceSettings };
    }
    if (command === 'soundboard_outputs_get') {
      return { outputs: [] };
    }
    // Any other status: an empty answer, read once (a `null` one is asked for
    // again on every paint).
    return {};
  },
};

const { state } = await import('../../web/app/core/state.js');
const { renderView } = await import('../../web/app/views/view.js');
const { loadDeviceSettings } = await import('../../web/app/views/settings.js');

state.page = 'settings';
await loadDeviceSettings();

const byId = (id) => view.querySelector(`#${id}`);

// Clicks a switch the way a user does: the focus lands on it, then `change`.
// `focus: false` is a change with the focus elsewhere (nothing focused).
async function click(id, { focus = true } = {}) {
  const box = byId(id);
  assert.ok(box, `switch #${id} not painted`);
  if (focus) {
    box.focus();
  } else {
    document.activeElement = null;
  }
  box.checked = !box.checked;
  await Promise.all((box.listeners.change || []).map((handler) => handler({ target: box })));
  // settings_set is answered on a later tick.
  await new Promise((resolve) => setImmediate(resolve));
}

test('« Écouter dans le casque » shows and hides its rows at once', async () => {
  renderView();
  assert.equal(byId('settings-soundboard-output'), null, 'monitor off: no output row');

  await click('settings-soundboard-monitor');
  assert.equal(deviceSettings.soundboard.monitor, true, 'the change is saved');
  assert.ok(byId('settings-soundboard-output'), 'monitor on: the output row is shown without a reload');
  assert.ok(byId('settings-soundboard-monitor-volume'), 'monitor on: the headphones volume is shown');
  assert.equal(document.activeElement, byId('settings-soundboard-monitor'), 'the focus stays on the switch');
  assert.deepEqual(document.lastFocusOptions, { preventScroll: true }, 'the focus put back does not scroll the page');

  await click('settings-soundboard-monitor');
  assert.equal(deviceSettings.soundboard.monitor, false);
  assert.equal(byId('settings-soundboard-output'), null, 'monitor off again: the output row is gone');
  assert.equal(byId('settings-soundboard-monitor-volume'), null);
});

test('« Push-to-talk » shows and hides its rows at once', async () => {
  renderView();
  assert.equal(byId('settings-soundboard-ptt-release'), null);

  await click('settings-soundboard-ptt');
  assert.equal(deviceSettings.soundboard.pushToTalk, true);
  assert.ok(byId('settings-soundboard-ptt-release'), 'push-to-talk on: its rows are shown without a reload');
  assert.equal(document.activeElement, byId('settings-soundboard-ptt'), 'the focus stays on the switch');

  await click('settings-soundboard-ptt');
  assert.equal(byId('settings-soundboard-ptt-release'), null);
});

test('a switch that changes no row still leaves the page alone while focused', async () => {
  renderView();
  const before = byId('settings-soundboard-mute-voice');
  await click('settings-soundboard-mute-voice');
  assert.equal(deviceSettings.soundboard.muteVoice, true, 'the change is saved');
  assert.equal(byId('settings-soundboard-mute-voice'), before, 'no repaint under the focused switch');
});

test('a switch that changes no row repaints the page when nothing is focused', async () => {
  renderView();
  const before = byId('settings-soundboard-mute-voice');
  await click('settings-soundboard-mute-voice', { focus: false });
  assert.notEqual(byId('settings-soundboard-mute-voice'), before, 'repainted with the saved value');
});

test('a switch outside the soundboard keeps the old rule: no repaint while focused', async () => {
  renderView();
  const before = byId('settings-show-text');
  assert.ok(before, 'the « show text » switch is painted');
  await click('settings-show-text');
  assert.equal(deviceSettings.showText, before.checked, 'the change is saved');
  assert.equal(byId('settings-show-text'), before, 'no repaint under the focused switch');
});

test('« Écouter dans le casque » changed without focus still shows its rows', async () => {
  deviceSettings = { ...deviceSettings, soundboard: { ...deviceSettings.soundboard, monitor: false } };
  await loadDeviceSettings();
  renderView();
  await click('settings-soundboard-monitor', { focus: false });
  assert.ok(byId('settings-soundboard-output'), 'the output row is shown');
  assert.equal(document.activeElement, null, 'no focus is invented');
});

test('leaving the settings before the save lands paints nothing', async () => {
  renderView();
  let release;
  holdSave = { promise: new Promise((resolve) => (release = resolve)) };
  const box = byId('settings-soundboard-monitor');
  box.focus();
  box.checked = !box.checked;
  const saving = Promise.all((box.listeners.change || []).map((handler) => handler({ target: box })));
  // The user goes to the board of a guild in the meantime.
  state.page = 'guild';
  state.activeGuildId = null;
  const painted = view.children[0];
  release();
  await saving;
  holdSave = null;
  assert.equal(view.children[0], painted, 'the view left is not repainted');
  state.page = 'settings';
});
