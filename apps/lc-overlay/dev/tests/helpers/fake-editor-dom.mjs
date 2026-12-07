// Minimal DOM for driving the audio/video editor in node:test.
//
// It provides what `h()`, the montage timeline, the editor frame and a media
// element use, and nothing else. Every global it installs is restored by
// `restore()`; the test file calls it in an `after()` hook. The fake document
// also keeps every node it created, so a test can observe a node the editor
// wrote to after detaching it from the visible tree (the historical result
// line, for example).
//
// Install it BEFORE importing any module that reads `window` at load time
// (`core/ipc.js` does): the test file installs the DOM, then imports `av.js`
// and `montage-timeline.js` dynamically.

const realSetTimeout = globalThis.setTimeout;

// --- Nodes ---------------------------------------------------------------

// A selector list (`a, b`) matches when one of its selectors does. Commas
// inside an attribute selector do not split it.
function matchesSelector(node, selector) {
  const parts = [];
  let depth = 0;
  let start = 0;
  const text = String(selector);
  for (let index = 0; index < text.length; index += 1) {
    if (text[index] === '[') {
      depth += 1;
    } else if (text[index] === ']') {
      depth -= 1;
    } else if (text[index] === ',' && depth === 0) {
      parts.push(text.slice(start, index));
      start = index + 1;
    }
  }
  parts.push(text.slice(start));
  return parts.some((part) => matchesCompound(node, part));
}

function matchesCompound(node, selector) {
  let rest = String(selector).trim();
  if (!rest) {
    return false;
  }
  for (const match of [...rest.matchAll(/\[([^\]]+)\]/g)]) {
    const body = match[1];
    const equal = body.indexOf('=');
    const name = (equal === -1 ? body : body.slice(0, equal)).trim();
    let actual;
    if (name.startsWith('data-')) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());
      actual = node.dataset[key];
    } else if (name === 'class') {
      actual = node.className;
    } else if (Object.prototype.hasOwnProperty.call(node, name)) {
      actual = node[name];
    } else {
      actual = node.getAttribute(name);
    }
    if (actual === null || actual === undefined) {
      return false;
    }
    if (equal !== -1) {
      const expected = body
        .slice(equal + 1)
        .trim()
        .replace(/^["']|["']$/g, '');
      if (String(actual) !== expected) {
        return false;
      }
    }
    rest = rest.replace(match[0], '');
  }
  for (const match of [...rest.matchAll(/#([\w-]+)/g)]) {
    if (node.id !== match[1]) {
      return false;
    }
  }
  for (const match of [...rest.matchAll(/\.([\w-]+)/g)]) {
    if (!node.classList.contains(match[1])) {
      return false;
    }
  }
  const tag = rest.replace(/#[\w-]+/g, '').replace(/\.[\w-]+/g, '').trim();
  if (tag && tag !== '*' && node.tagName !== tag.toUpperCase()) {
    return false;
  }
  return true;
}

function makeClassList(node) {
  const names = () => new Set(String(node.className || '').split(/\s+/).filter(Boolean));
  const write = (set) => {
    node.className = [...set].join(' ');
  };
  return {
    add(...values) {
      const set = names();
      for (const value of values) {
        set.add(value);
      }
      write(set);
    },
    remove(...values) {
      const set = names();
      for (const value of values) {
        set.delete(value);
      }
      write(set);
    },
    toggle(value, force) {
      const set = names();
      const on = force === undefined ? !set.has(value) : Boolean(force);
      if (on) {
        set.add(value);
      } else {
        set.delete(value);
      }
      write(set);
      return on;
    },
    contains(value) {
      return names().has(value);
    },
  };
}

function makeCanvasContext() {
  return {
    fillStyle: '',
    strokeStyle: '',
    font: '',
    textBaseline: '',
    lineWidth: 1,
    setTransform() {},
    clearRect() {},
    fillRect() {},
    beginPath() {},
    closePath() {},
    moveTo() {},
    lineTo() {},
    rect() {},
    clip() {},
    stroke() {},
    fill() {},
    fillText() {},
    drawImage() {},
    save() {},
    restore() {},
    translate() {},
    scale() {},
    rotate() {},
  };
}

class FakeNode {
  constructor(tag) {
    this.tagName = String(tag).toUpperCase();
    this.children = [];
    this.parentElement = null;
    this.style = {
      setProperty(name, value) {
        this[name] = value;
      },
    };
    this.dataset = {};
    this.attributes = {};
    this.listeners = new Map();
    this.className = '';
    this.id = '';
    this._text = '';
    this.classList = makeClassList(this);
    this.hidden = false;
    this.title = '';
    this.value = '';
    this.placeholder = '';
    this.checked = false;
    this.disabled = false;
    this.multiple = false;
    this.files = null;
    this.scrollLeft = 0;
    this.scrollTop = 0;
    this.clientWidth = 800;
    this.clientHeight = 480;
    this.offsetWidth = 800;
    this.offsetHeight = 480;
    this.isConnected = true;
    this._context = null;
  }

  get textContent() {
    if (this.children.length === 0) {
      return this._text;
    }
    return this.children
      .map((child) => (child && typeof child.textContent === 'string' ? child.textContent : String(child)))
      .join('');
  }

  set textContent(value) {
    this.children = [];
    this._text = String(value);
  }

  get firstElementChild() {
    return this.children.find((child) => child instanceof FakeNode) || null;
  }

  get lastElementChild() {
    const elements = this.children.filter((child) => child instanceof FakeNode);
    return elements[elements.length - 1] || null;
  }

  append(...nodes) {
    for (const node of nodes.flat()) {
      const child = node instanceof FakeNode ? node : this.ownerDocument().createTextNode(String(node));
      if (child.parentElement) {
        child.parentElement.children = child.parentElement.children.filter((item) => item !== child);
      }
      child.parentElement = this;
      this.children.push(child);
    }
  }

  prepend(...nodes) {
    const kept = this.children;
    this.children = [];
    this.append(...nodes);
    const added = this.children;
    this.children = [...added, ...kept.filter((child) => !added.includes(child))];
  }

  appendChild(node) {
    this.append(node);
    return node;
  }

  replaceChildren(...nodes) {
    for (const child of this.children) {
      child.parentElement = null;
    }
    this.children = [];
    this._text = '';
    this.append(...nodes);
  }

  remove() {
    if (this.parentElement) {
      this.parentElement.children = this.parentElement.children.filter((child) => child !== this);
      this.parentElement = null;
    }
  }

  ownerDocument() {
    return fakeDocument;
  }

  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name === 'id') {
      this.id = String(value);
    } else if (name === 'class') {
      this.className = String(value);
    } else if (name === 'hidden') {
      this.hidden = true;
    } else if (name === 'placeholder') {
      this.placeholder = String(value);
    } else if (name === 'value') {
      this.value = String(value);
    } else if (name === 'checked') {
      this.checked = true;
    } else if (name.startsWith('data-')) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());
      this.dataset[key] = String(value);
    }
  }

  removeAttribute(name) {
    delete this.attributes[name];
    if (name === 'hidden') {
      this.hidden = false;
    } else if (name === 'class') {
      this.className = '';
    } else if (name === 'placeholder') {
      this.placeholder = '';
    } else if (name.startsWith('data-')) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());
      delete this.dataset[key];
    }
  }

  getAttribute(name) {
    return Object.prototype.hasOwnProperty.call(this.attributes, name) ? this.attributes[name] : null;
  }

  addEventListener(type, listener, options) {
    const entry =
      options && options.once
        ? (event) => {
            this.removeEventListener(type, listener);
            listener.call(this, event);
          }
        : listener;
    entry.__original = listener;
    if (!this.listeners.has(type)) {
      this.listeners.set(type, []);
    }
    this.listeners.get(type).push(entry);
  }

  removeEventListener(type, listener) {
    const list = this.listeners.get(type) || [];
    this.listeners.set(
      type,
      list.filter((entry) => entry !== listener && entry.__original !== listener),
    );
  }

  dispatch(type, props = {}) {
    return this.dispatchEvent({ type, ...props });
  }

  dispatchEvent(event) {
    const detail = event || {};
    detail.target = detail.target || this;
    detail.currentTarget = this;
    detail.preventDefault = detail.preventDefault || function preventDefault() {
      detail.defaultPrevented = true;
    };
    detail.stopPropagation = detail.stopPropagation || function stopPropagation() {
      detail.propagationStopped = true;
    };
    const listeners = [...(this.listeners.get(detail.type) || [])];
    for (const listener of listeners) {
      listener.call(this, detail);
    }
    return !detail.defaultPrevented;
  }

  closest(selector) {
    let node = this;
    while (node) {
      if (node.matches && node.matches(selector)) {
        return node;
      }
      node = node.parentElement;
    }
    return null;
  }

  matches(selector) {
    return matchesSelector(this, selector);
  }

  querySelectorAll(selector) {
    const found = [];
    const walk = (node) => {
      for (const child of node.children) {
        if (child instanceof FakeNode && child.matches(selector)) {
          found.push(child);
        }
        if (child instanceof FakeNode) {
          walk(child);
        }
      }
    };
    walk(this);
    return found;
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }

  contains(node) {
    if (node === this) {
      return true;
    }
    return this.children.some((child) => child instanceof FakeNode && child.contains(node));
  }

  setPointerCapture() {}

  releasePointerCapture() {}

  focus() {
    fakeDocument.activeElement = this;
  }

  blur() {
    if (fakeDocument.activeElement === this) {
      fakeDocument.activeElement = null;
    }
  }

  click() {
    this.dispatch('click');
  }

  scrollIntoView() {}

  // The title field puts the caret at the end of its text; the soundboard
  // search field gets its caret back after a repaint.
  setSelectionRange(start, end) {
    // A slider or a box has no caret: a browser refuses.
    if (['range', 'checkbox', 'radio', 'color', 'file'].includes(this.getAttribute('type'))) {
      throw new Error(`InvalidStateError: no selection on a ${this.getAttribute('type')} input`);
    }
    this.selectionStart = start;
    this.selectionEnd = end;
  }

  getContext() {
    if (!this._context) {
      this._context = makeCanvasContext();
    }
    return this._context;
  }

  getBoundingClientRect() {
    return {
      left: 0,
      top: 0,
      width: this.clientWidth,
      height: this.clientHeight,
      right: this.clientWidth,
      bottom: this.clientHeight,
    };
  }
}

// A <video>/<audio> stand-in. Assigning `src` reports the metadata registered
// for that URL on the next microtask, once `loadMetadata` has installed its
// listeners. `load()` is a no-op: the fake file never needs reloading.
// An option without a value of its own takes its text as its value, as in a
// browser: a forgotten `value: ''` would send the label.
class FakeOptionElement extends FakeNode {
  constructor(tag) {
    super(tag);
    this._value = null;
  }

  get value() {
    return this._value === null ? this.textContent : this._value;
  }

  set value(value) {
    this._value = String(value);
  }
}

class FakeMediaElement extends FakeNode {
  constructor(tag) {
    super(tag);
    this.preload = '';
    this.duration = 0;
    this.videoWidth = 0;
    this.videoHeight = 0;
    this.paused = true;
    this.ended = false;
    this.currentTime = 0;
    this.playbackRate = 1;
    this.volume = 1;
    this._src = '';
    this._metadataQueued = false;
  }

  get src() {
    return this._src;
  }

  set src(value) {
    this._src = String(value || '');
    this._queueMetadata();
  }

  get currentSrc() {
    return this._src;
  }

  setAttribute(name, value) {
    super.setAttribute(name, value);
    if (name === 'src') {
      this._src = String(value || '');
      this._queueMetadata();
    }
  }

  removeAttribute(name) {
    super.removeAttribute(name);
    if (name === 'src') {
      this._src = '';
    }
  }

  _queueMetadata() {
    if (this._metadataQueued) {
      return;
    }
    this._metadataQueued = true;
    // A file registered with `hold` (a promise) reports its metadata only once
    // that promise settles, so a test can keep a load in flight.
    const file = fakeEnvironment.mediaMetadata.get(this._src) || { durationSec: 0, videoWidth: 0 };
    const metadata = () => {
      this._metadataQueued = false;
      if (file.error) {
        this.dispatchEvent({ type: 'error' });
        return;
      }
      this.duration = Number(file.durationSec) || 0;
      this.videoWidth = Number(file.videoWidth) || 0;
      this.videoHeight = Number(file.videoHeight) || 0;
      this.dispatchEvent({ type: 'loadedmetadata' });
    };
    if (file.hold) {
      file.hold.then(metadata);
    } else {
      queueMicrotask(metadata);
    }
  }

  load() {}

  play() {
    this.paused = false;
    return Promise.resolve();
  }

  pause() {
    this.paused = true;
  }
}

function unrefSetTimeout(callback, delay, ...args) {
  const timer = realSetTimeout(callback, delay, ...args);
  if (timer && typeof timer.unref === 'function') {
    timer.unref();
  }
  return timer;
}

// --- Document, window and globals ---------------------------------------

let fakeDocument;
let fakeWindow;
let fakeEnvironment;

// A browser refuses an element name that is not a valid XML name
// (`InvalidCharacterError`), an empty one included.
function checkedTag(tag) {
  const name = String(tag);
  if (!/^[A-Za-z][\w.-]*$/.test(name)) {
    throw new Error(`InvalidCharacterError: "${name}" is not a valid element name`);
  }
  return name;
}

function createDocument(created) {
  const document = {
    body: new FakeNode('body'),
    documentElement: new FakeNode('html'),
    head: new FakeNode('head'),
    activeElement: null,
    hidden: false,
    visibilityState: 'visible',
    createElement(rawTag) {
      const tag = checkedTag(rawTag);
      const lower = String(tag).toLowerCase();
      const node =
        lower === 'video' || lower === 'audio' ? new FakeMediaElement(tag) : lower === 'option' ? new FakeOptionElement(tag) : new FakeNode(tag);
      created.push(node);
      return node;
    },
    createElementNS(namespace, tag) {
      const node = new FakeNode(checkedTag(tag));
      created.push(node);
      return node;
    },
    createTextNode(text) {
      const node = new FakeNode('#text');
      node._text = String(text);
      return node;
    },
    createDocumentFragment() {
      return new FakeNode('#fragment');
    },
    getElementById(id) {
      let found = null;
      const walk = (node) => {
        if (found) {
          return;
        }
        if (node.id === id) {
          found = node;
          return;
        }
        for (const child of node.children) {
          if (child instanceof FakeNode) {
            walk(child);
          }
        }
      };
      walk(document.body);
      return found;
    },
    querySelector(selector) {
      return document.body.querySelector(selector);
    },
    querySelectorAll(selector) {
      return document.body.querySelectorAll(selector);
    },
    addEventListener() {},
    removeEventListener() {},
    dispatchEvent() {
      return true;
    },
    elementsFromPoint() {
      return [];
    },
    hasFocus() {
      return true;
    },
  };
  return document;
}

export function installFakeEditorDom() {
  const created = [];
  const windowListeners = new Map();
  fakeDocument = createDocument(created);
  // A dialog root, as the real page always has one.
  const dialogRoot = new FakeNode('div');
  dialogRoot.setAttribute('id', 'dialog-root');
  fakeDocument.body.append(dialogRoot);

  const addWindowListener = (type, listener, options) => {
    const entry =
      options && options.once
        ? (event) => {
            removeWindowListener(type, listener);
            listener.call(fakeWindow, event);
          }
        : listener;
    entry.__original = listener;
    entry.__capture = options === true || Boolean(options && options.capture);
    if (!windowListeners.has(type)) {
      windowListeners.set(type, []);
    }
    windowListeners.get(type).push(entry);
  };
  const removeWindowListener = (type, listener) => {
    const list = windowListeners.get(type) || [];
    windowListeners.set(
      type,
      list.filter((entry) => entry !== listener && entry.__original !== listener),
    );
  };

  fakeWindow = {
    __TAURI_INTERNALS__: {
      invoke: async () => ({ ok: true }),
      transformCallback: () => 1,
    },
    devicePixelRatio: 1,
    innerWidth: 1200,
    innerHeight: 900,
    document: fakeDocument,
    addEventListener: addWindowListener,
    removeEventListener: removeWindowListener,
    dispatch(type, props = {}) {
      const event = { type, ...props };
      event.target = event.target || fakeWindow;
      event.currentTarget = fakeWindow;
      event.preventDefault = event.preventDefault || function preventDefault() {
        event.defaultPrevented = true;
      };
      event.stopPropagation = event.stopPropagation || function stopPropagation() {
        event.propagationStopped = true;
      };
      // The event comes from the page: the window's capture listeners hear it
      // first, and one that stops it keeps it from the others.
      const listeners = [...(windowListeners.get(type) || [])];
      for (const listener of listeners.filter((entry) => entry.__capture)) {
        listener.call(fakeWindow, event);
      }
      if (!event.propagationStopped) {
        for (const listener of listeners.filter((entry) => !entry.__capture)) {
          listener.call(fakeWindow, event);
        }
      }
      return !event.defaultPrevented;
    },
    matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
    setTimeout: unrefSetTimeout,
    clearTimeout: globalThis.clearTimeout,
  };

  fakeEnvironment = {
    document: fakeDocument,
    window: fakeWindow,
    created,
    windowListeners,
    mediaMetadata: new Map(),
    setMediaMetadata(url, metadata) {
      fakeEnvironment.mediaMetadata.set(String(url), metadata);
    },
    reset() {
      fakeDocument.body.replaceChildren();
      const root = new FakeNode('div');
      root.setAttribute('id', 'dialog-root');
      fakeDocument.body.append(root);
      fakeDocument.activeElement = null;
      fakeDocument.documentElement.dataset = {};
      created.length = 0;
      windowListeners.clear();
      fakeEnvironment.mediaMetadata.clear();
    },
    findCreated(predicate) {
      return created.find(predicate) || null;
    },
    nodesByClass(name) {
      return created.filter((node) => node.classList && node.classList.contains(name));
    },
    toasts() {
      const root = fakeDocument.getElementById('toasts');
      return root
        ? root.querySelectorAll('.toast').map((node) => ({
            message: node.dataset.message,
            error: node.classList.contains('is-error'),
          }))
        : [];
    },
    createFrame() {
      const node = new FakeNode('div');
      const stage = new FakeNode('div');
      const rail = new FakeNode('div');
      const panel = new FakeNode('aside');
      const timeline = new FakeNode('footer');
      node.append(stage, rail, panel, timeline);
      return {
        node,
        stage,
        rail,
        panel,
        timeline,
        status: '',
        refreshHistory() {},
        setStatus(text) {
          this.status = text || '';
        },
        setExtra(content) {
          this.extra = content;
        },
      };
    },
    sourceElement(className) {
      return created.find((node) => node.classList && node.classList.contains(className)) || null;
    },
  };

  const savedGlobals = new Map();
  const setGlobal = (name, value) => {
    if (!savedGlobals.has(name)) {
      savedGlobals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
    }
    Object.defineProperty(globalThis, name, {
      configurable: true,
      enumerable: true,
      writable: true,
      value,
    });
  };

  setGlobal('window', fakeWindow);
  setGlobal('document', fakeDocument);
  setGlobal('Node', FakeNode);
  setGlobal('Element', FakeNode);
  setGlobal('HTMLElement', FakeNode);
  setGlobal('HTMLButtonElement', FakeNode);
  setGlobal('HTMLInputElement', FakeNode);
  setGlobal('CustomEvent', class FakeCustomEvent {
    constructor(type, init = {}) {
      this.type = type;
      this.detail = init.detail;
      Object.assign(this, init);
    }
  });
  setGlobal('Event', class FakeEvent {
    constructor(type, init = {}) {
      this.type = type;
      Object.assign(this, init);
    }
    preventDefault() {
      this.defaultPrevented = true;
    }
  });
  setGlobal('getComputedStyle', () => ({
    paddingLeft: '0',
    paddingRight: '0',
    getPropertyValue: () => '',
  }));
  setGlobal('requestAnimationFrame', () => 1);
  setGlobal('cancelAnimationFrame', () => {});
  setGlobal('ResizeObserver', class {
    observe() {}
    disconnect() {}
  });
  setGlobal('IntersectionObserver', class {
    observe() {}
    disconnect() {}
  });
  setGlobal('MutationObserver', class {
    observe() {}
    disconnect() {}
  });
  setGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  setGlobal('localStorage', {
    getItem: () => null,
    setItem() {},
    removeItem() {},
  });
  setGlobal('sessionStorage', globalThis.localStorage);
  setGlobal('navigator', {
    userAgent: 'node',
    language: 'fr',
    languages: ['fr'],
    clipboard: { writeText: async () => {} },
  });
  setGlobal('location', { href: 'http://localhost/', reload() {}, search: '' });
  setGlobal('innerWidth', 1200);
  setGlobal('innerHeight', 900);
  setGlobal('devicePixelRatio', 1);
  setGlobal('fetch', async () => ({ ok: true, json: async () => ({}) }));
  setGlobal('setTimeout', unrefSetTimeout);
  setGlobal('addEventListener', addWindowListener);
  setGlobal('removeEventListener', removeWindowListener);

  fakeEnvironment.restore = () => {
    globalThis.setTimeout = realSetTimeout;
    for (const [name, descriptor] of savedGlobals) {
      if (descriptor) {
        Object.defineProperty(globalThis, name, descriptor);
      } else {
        delete globalThis[name];
      }
    }
  };
  return fakeEnvironment;
}
