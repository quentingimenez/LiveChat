// A fake DOM just big enough to paint the device settings page in node:
// nodes with children, attributes, listeners, `.class`/`#id`/tag selectors and
// the focus, plus the browser globals the page reads at import. Install it
// before importing any module of the page (core/ipc.js reads
// `__TAURI_INTERNALS__` at import): `installFakeSettingsDom(invoke)`, then
// `await import(...)`.
//
// Each test file runs in its own process (node --test isolates files), so the
// globals defined here do not leak into the others.

export class FakeNode {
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

// Installs the fake page: `#view` (a `main.view`), `document`, the browser
// globals, timers that never keep the process alive, and `invoke` as the
// shell (`(command, args) => answer`). Returns the view and a lookup by id.
export function installFakeSettingsDom(invoke) {
  // The listeners of `document` and `window`, for `emitDocument`/`emitWindow`.
  const documentListeners = {};
  const windowListeners = {};
  const listen = (map, type, handler) => (map[type] ||= []).push(handler);
  const unlisten = (map, type, handler) => {
    map[type] = (map[type] || []).filter((one) => one !== handler);
  };
  const emit = (map, type, event = {}) => [...(map[type] || [])].forEach((handler) => handler({ type, ...event }));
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
    addEventListener: (type, handler) => listen(documentListeners, type, handler),
    removeEventListener: (type, handler) => unlisten(documentListeners, type, handler),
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
  globalThis.addEventListener = (type, handler) => listen(windowListeners, type, handler);
  globalThis.removeEventListener = (type, handler) => unlisten(windowListeners, type, handler);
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

  // The shell's events the page listens to (`listen` of core/ipc.js), for
  // `emitShell`; `invoke` still answers `plugin:event|listen` itself.
  const callbacks = [];
  const shellListeners = {};
  globalThis.__TAURI_INTERNALS__ = {
    transformCallback: (callback) => callbacks.push(callback) - 1,
    invoke: (command, args, options) => {
      if (command === 'plugin:event|listen') {
        listen(shellListeners, args.event, args.handler);
      }
      return invoke(command, args, options);
    },
  };
  return {
    view,
    byId: (id) => view.querySelector(`#${id}`),
    emitDocument: (type, event) => emit(documentListeners, type, event),
    emitWindow: (type, event) => emit(windowListeners, type, event),
    emitShell: (event, payload) => [...(shellListeners[event] || [])].forEach((id) => callbacks[id]({ event, payload })),
  };
}
