// Montage — la timeline DOM (montage-timeline.js) : rognage au pointeur,
// annulation du geste, import de fichiers et nettoyage des sources uploadées.
//
// Ce que ce fichier protège :
//  - un rognage accumule le déplacement total depuis le début du geste, donc
//    un très petit mouvement répété ne disparaît pas dans l'arrondi à la
//    milliseconde ;
//  - un rognage refusé par le modèle garde le dernier bord accepté, pas l'état
//    du début du geste ;
//  - un pointercancel termine un glissement (clip et poignée) comme un
//    pointerup : les écouteurs partent et le modèle ne bouge plus ;
//  - un pointercancel termine aussi le scrub de la règle : les trois
//    écouteurs partent et un pointermove ultérieur ne cherche plus ;
//  - un fichier est jugé sur son extension, pas sur son type MIME, et la liste
//    du sélecteur vient du modèle ; une vidéo sans image devient un son ;
//  - une source uploadée est supprimée sur le serveur quand l'éditeur est
//    détruit pendant l'envoi, quand il est détruit pendant la lecture des
//    métadonnées (URL révoquée + DELETE), quand le flux est illisible ou quand
//    le modèle refuse la source ;
//  - setClipEdit refuse sans rien changer et repeint les pistes quand il
//    accepte.
//
// Le DOM factice ne reproduit que ce que h() et les gestes utilisent. Le pont
// Tauri est simulé au niveau de core/ipc.js : les vraies fonctions
// apiForGuild et startFileUpload tournent, et chaque requête est enregistrée.

import assert from 'node:assert/strict';
import { after, test } from 'node:test';

import {
  MAX_SOURCES,
  MONTAGE_FILE_EXTENSIONS,
  addClip,
  addSource,
  createMontage,
} from '../../web/app/views/editor/montage-model.js';

const realSetTimeout = globalThis.setTimeout;

// --- Fake DOM -------------------------------------------------------------

const objectUrls = new Map();
const revokedObjectUrls = [];

class FakeNode {
  constructor(tag) {
    this.tagName = String(tag).toUpperCase();
    this.children = [];
    this.parentElement = null;
    this.style = {};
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
    this.checked = false;
    this.disabled = false;
    this.multiple = false;
    this.files = null;
    this.scrollLeft = 0;
    this.scrollTop = 0;
    this.clientWidth = 0;
    this.clientHeight = 0;
    this.offsetWidth = 0;
    this.offsetHeight = 0;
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
      const child = node instanceof FakeNode ? node : fakeDocument.createTextNode(String(node));
      if (child.parentElement) {
        child.parentElement.children = child.parentElement.children.filter((item) => item !== child);
      }
      child.parentElement = this;
      this.children.push(child);
    }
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

  setAttribute(name, value) {
    this.attributes[name] = String(value);
    if (name === 'id') {
      this.id = String(value);
    } else if (name === 'class') {
      this.className = String(value);
    } else if (name === 'hidden') {
      this.hidden = true;
    } else if (name.startsWith('data-')) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());
      this.dataset[key] = String(value);
    }
  }

  removeAttribute(name) {
    delete this.attributes[name];
    if (name === 'hidden') {
      this.hidden = false;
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

  setPointerCapture() {}

  releasePointerCapture() {}

  focus() {}

  blur() {}

  click() {
    this.dispatch('click');
  }

  scrollIntoView() {}

  getContext() {
    if (!this._context) {
      this._context = {
        fillStyle: '',
        strokeStyle: '',
        font: '',
        textBaseline: '',
        setTransform() {},
        fillRect() {},
        beginPath() {},
        moveTo() {},
        lineTo() {},
        stroke() {},
        fillText() {},
        clearRect() {},
        save() {},
        restore() {},
      };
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

// A <video>/<audio> stand-in: assigning `src` finds the fake file registered by
// URL.createObjectURL and reports its metadata on the next microtask, once the
// probe's listeners are installed. A test can give the metadata a `gate` to
// hold that event open (the timeline is destroyed while metadata is read).
class FakeMediaElement extends FakeNode {
  constructor(tag) {
    super(tag);
    this.preload = '';
    this.duration = 0;
    this.videoWidth = 0;
    this._src = '';
    this.__dispatched = false;
  }

  get src() {
    return this._src;
  }

  set src(value) {
    this._src = String(value);
    const file = objectUrls.get(this._src);
    const metadata = (file && file.__metadata) || { durationSec: 0, videoWidth: 0 };
    const announce = () => {
      if (this.__dispatched) {
        return;
      }
      this.__dispatched = true;
      if (metadata.error) {
        this.dispatchEvent({ type: 'error' });
        return;
      }
      this.duration = Number(metadata.durationSec) || 0;
      this.videoWidth = Number(metadata.videoWidth) || 0;
      this.dispatchEvent({ type: 'loadedmetadata' });
    };
    if (metadata.gate) {
      metadata.gate.promise.then(announce);
    } else {
      queueMicrotask(announce);
    }
  }

  removeAttribute(name) {
    super.removeAttribute(name);
    if (name === 'src') {
      this._src = '';
    }
  }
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

function matchesSelector(node, selector) {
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
  if (tag && node.tagName !== tag.toUpperCase()) {
    return false;
  }
  return true;
}

const fakeDocument = {
  body: new FakeNode('body'),
  documentElement: new FakeNode('html'),
  head: new FakeNode('head'),
  activeElement: null,
  hidden: false,
  visibilityState: 'visible',
  createElement(tag) {
    return tag === 'video' || tag === 'audio' ? new FakeMediaElement(tag) : new FakeNode(tag);
  },
  createElementNS(namespace, tag) {
    return new FakeNode(tag);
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
        walk(child);
      }
    };
    walk(fakeDocument.body);
    return found;
  },
  querySelector() {
    return null;
  },
  querySelectorAll() {
    return [];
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

const windowListeners = new Map();

function addWindowListener(type, listener, options) {
  const entry =
    options && options.once
      ? (event) => {
          removeWindowListener(type, listener);
          listener.call(fakeWindow, event);
        }
      : listener;
  entry.__original = listener;
  if (!windowListeners.has(type)) {
    windowListeners.set(type, []);
  }
  windowListeners.get(type).push(entry);
}

function removeWindowListener(type, listener) {
  const list = windowListeners.get(type) || [];
  windowListeners.set(
    type,
    list.filter((entry) => entry !== listener && entry.__original !== listener),
  );
}

const fakeWindow = {
  __TAURI_INTERNALS__: {
    invoke,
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
    event.stopPropagation = event.stopPropagation || function stopPropagation() {};
    for (const listener of [...(windowListeners.get(type) || [])]) {
      listener.call(fakeWindow, event);
    }
    return !event.defaultPrevented;
  },
  matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
  setTimeout: unrefSetTimeout,
  clearTimeout: globalThis.clearTimeout,
};

function unrefSetTimeout(callback, delay, ...args) {
  const timer = realSetTimeout(callback, delay, ...args);
  if (timer && typeof timer.unref === 'function') {
    timer.unref();
  }
  return timer;
}

const savedGlobals = new Map();

function setGlobal(name, value) {
  if (!savedGlobals.has(name)) {
    savedGlobals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
  }
  Object.defineProperty(globalThis, name, {
    configurable: true,
    enumerable: true,
    writable: true,
    value,
  });
}

setGlobal('window', fakeWindow);
setGlobal('document', fakeDocument);
setGlobal('Node', FakeNode);
setGlobal('Element', FakeNode);
setGlobal('HTMLElement', FakeNode);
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

const savedCreateObjectURL = Object.getOwnPropertyDescriptor(URL, 'createObjectURL');
const savedRevokeObjectURL = Object.getOwnPropertyDescriptor(URL, 'revokeObjectURL');
let objectUrlSequence = 0;

Object.defineProperty(URL, 'createObjectURL', {
  configurable: true,
  writable: true,
  value(file) {
    objectUrlSequence += 1;
    const url = `blob:montage-${objectUrlSequence}`;
    objectUrls.set(url, file);
    return url;
  },
});
Object.defineProperty(URL, 'revokeObjectURL', {
  configurable: true,
  writable: true,
  value(url) {
    revokedObjectUrls.push(url);
    objectUrls.delete(url);
  },
});

// --- Fake Tauri bridge ----------------------------------------------------

const requests = [];
let uploadSourceId = 'source-1';
let finishGate = null;

async function invoke(command, args) {
  requests.push({ command, args });
  if (command === 'media_upload_start') {
    return { uploadId: 'upload-1' };
  }
  if (command === 'media_upload_finish') {
    if (finishGate) {
      await finishGate.promise;
    }
    return { ok: true, status: 201, body: { sourceId: uploadSourceId } };
  }
  if (command === 'media_upload_chunk') {
    return {};
  }
  if (command === 'guild_api') {
    return { ok: true, status: 204, body: {} };
  }
  return { ok: true };
}

// --- Module under test ----------------------------------------------------

const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');
const { state } = await import('../../web/app/core/state.js');

after(() => {
  globalThis.setTimeout = realSetTimeout;
  for (const [name, descriptor] of savedGlobals) {
    if (descriptor) {
      Object.defineProperty(globalThis, name, descriptor);
    } else {
      delete globalThis[name];
    }
  }
  if (savedCreateObjectURL) {
    Object.defineProperty(URL, 'createObjectURL', savedCreateObjectURL);
  } else {
    delete URL.createObjectURL;
  }
  if (savedRevokeObjectURL) {
    Object.defineProperty(URL, 'revokeObjectURL', savedRevokeObjectURL);
  } else {
    delete URL.revokeObjectURL;
  }
});

// --- Helpers --------------------------------------------------------------

function resetWorld() {
  requests.length = 0;
  finishGate = null;
  uploadSourceId = 'source-1';
  revokedObjectUrls.length = 0;
  objectUrls.clear();
  fakeDocument.body.replaceChildren();
  windowListeners.clear();
  state.uploads.length = 0;
  state.activeGuildId = 'guild-1';
}

function videoMontage({ durationSec = 20, start = 0, inSec = 0, outSec = 4 } = {}) {
  const montage = createMontage();
  const source = addSource(montage, {
    itemId: 'board-video',
    title: 'Vidéo de test',
    kind: 'video',
    durationSec,
    mediaUrl: 'https://overlay.test/video.mp4',
  });
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'video',
    start,
    inSec,
    outSec,
  });
  return { montage, source, clip };
}

function timelineFor(montage, options = {}) {
  return createMontageTimeline({
    montage,
    guildId: 'guild-1',
    ...options,
  });
}

function disableSnap(root) {
  const snap = root.querySelector('input[aria-label="Aimantation"]');
  assert.ok(snap, 'snap toggle exists');
  snap.checked = false;
}

function zoomToMax(root) {
  const zoom = root.querySelector('.montage-zoom');
  assert.ok(zoom, 'zoom input exists');
  zoom.value = '100';
  zoom.dispatch('input');
}

function clipNode(root, clip) {
  return root.querySelector(`[data-clip-id="${clip.id}"]`);
}

function handleNode(root, clip, edge) {
  const node = clipNode(root, clip);
  assert.ok(node, `clip ${clip.id} is rendered`);
  const handle = node.querySelector(`.montage-clip-handle.is-${edge}`);
  assert.ok(handle, `handle ${edge} is rendered`);
  return handle;
}

function fileInput(root) {
  const input = root.querySelector('input[type="file"]');
  assert.ok(input, 'file input exists');
  return input;
}

function fakeFile(name, type, metadata = {}) {
  return {
    name,
    type,
    size: 0,
    __metadata: metadata,
    slice() {
      throw new Error('the fake upload has no bytes to slice');
    },
  };
}

async function pickFiles(root, files) {
  const input = fileInput(root);
  input.files = files;
  input.dispatch('change');
}

function isCommand(request, command) {
  return request.command === command;
}

function deletes() {
  return requests.filter(
    (request) =>
      request.command === 'guild_api' &&
      request.args &&
      request.args.payload &&
      request.args.payload.method === 'DELETE',
  );
}

function uploadStarts() {
  return requests.filter((request) => isCommand(request, 'media_upload_start'));
}

function toasts() {
  const root = fakeDocument.getElementById('toasts');
  if (!root) {
    return [];
  }
  return root.querySelectorAll('.toast').map((node) => ({
    message: node.dataset.message,
    error: node.classList.contains('is-error'),
  }));
}

async function waitFor(predicate, label) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (predicate()) {
      return;
    }
    await new Promise((resolve) => realSetTimeout(resolve, 0));
  }
  assert.fail(`timed out waiting for ${label}`);
}

function deferred() {
  let resolve;
  const promise = new Promise((settle) => {
    resolve = settle;
  });
  return { promise, resolve };
}

// --- 1. Trim drag ---------------------------------------------------------

test('un rognage applique le déplacement total depuis le début du geste', () => {
  // At maximum zoom a pixel is 1/320 s. The edge must follow the pointer's
  // total offset, not the offset applied to the already-trimmed clip: applying
  // the total twice would drift by one pixel more on the second move.
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 20, start: 2, inSec: 2, outSec: 6 });
  const timeline = timelineFor(montage);
  disableSnap(timeline.element);
  zoomToMax(timeline.element);
  const handle = handleNode(timeline.element, clip, 'end');

  handle.dispatch('pointerdown', {
    button: 0,
    pointerType: 'mouse',
    buttons: 1,
    pointerId: 1,
    clientX: 100,
  });
  window.dispatch('pointermove', { clientX: 101, clientY: 10, pointerId: 1 });
  assert.equal(clip.out, 6.003);
  window.dispatch('pointermove', { clientX: 102, clientY: 10, pointerId: 1 });
  assert.equal(clip.out, 6.006);
  timeline.destroy();
});

test('les tout petits mouvements de rognage s’accumulent au lieu d’être arrondis à zéro', () => {
  // Five 0.1 px moves at 320 px/s are 0.0015625 s in total. A per-move delta
  // rounded to the millisecond would be 0 every time and the edge would stay
  // put; the drag must remember its start and apply the whole offset.
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 20, start: 2, inSec: 2, outSec: 6 });
  const timeline = timelineFor(montage);
  disableSnap(timeline.element);
  zoomToMax(timeline.element);
  const handle = handleNode(timeline.element, clip, 'end');

  handle.dispatch('pointerdown', {
    button: 0,
    pointerType: 'mouse',
    buttons: 1,
    pointerId: 2,
    clientX: 100,
  });
  for (let step = 1; step <= 5; step += 1) {
    window.dispatch('pointermove', {
      clientX: 100 + step * 0.1,
      clientY: 10,
      pointerId: 2,
    });
  }
  assert.equal(clip.out, 6.002);
  timeline.destroy();
});

test('un rognage refusé garde le dernier bord accepté, pas celui du début du geste', () => {
  // The first move is accepted (out 8 -> 7). The next one pushes the edge far
  // past the source and the model refuses it: the clip must stay on the last
  // accepted value (7), not snap back to the drag-start value (8).
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 10, start: 0, inSec: 0, outSec: 8 });
  const timeline = timelineFor(montage);
  disableSnap(timeline.element);
  const handle = handleNode(timeline.element, clip, 'end');

  handle.dispatch('pointerdown', {
    button: 0,
    pointerType: 'mouse',
    buttons: 1,
    pointerId: 3,
    clientX: 500,
  });
  window.dispatch('pointermove', { clientX: 458, clientY: 10, pointerId: 3 });
  assert.equal(clip.out, 7);
  window.dispatch('pointermove', { clientX: 80, clientY: 10, pointerId: 3 });
  assert.equal(clip.out, 7);
  assert.equal(clip.start, 0);
  assert.equal(clip.in, 0);
  timeline.destroy();
});

test('une poignée de début refusée garde elle aussi le dernier état accepté', () => {
  // Same rule on the other edge: start/in move together and a refused move
  // must restore the last accepted pair (3/3), not the drag-start pair (2/2).
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 10, start: 2, inSec: 2, outSec: 10 });
  const timeline = timelineFor(montage);
  disableSnap(timeline.element);
  const handle = handleNode(timeline.element, clip, 'start');

  handle.dispatch('pointerdown', {
    button: 0,
    pointerType: 'mouse',
    buttons: 1,
    pointerId: 4,
    clientX: 200,
  });
  window.dispatch('pointermove', { clientX: 242, clientY: 10, pointerId: 4 });
  assert.equal(clip.start, 3);
  assert.equal(clip.in, 3);
  window.dispatch('pointermove', { clientX: 800, clientY: 10, pointerId: 4 });
  assert.equal(clip.start, 3);
  assert.equal(clip.in, 3);
  assert.equal(clip.out, 10);
  timeline.destroy();
});

// --- 2. pointercancel -----------------------------------------------------

test('pointercancel termine un glissement de clip comme un relâchement', () => {
  // A cancelled pointer must run the same cleanup as pointerup: the window
  // listeners go away, the clip keeps its last position and a later move is
  // ignored. Losing the pointer used to leave the drag stuck.
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 20, start: 0, inSec: 0, outSec: 4 });
  let changes = 0;
  const timeline = timelineFor(montage, { onChange: () => { changes += 1; } });
  disableSnap(timeline.element);
  const node = clipNode(timeline.element, clip);

  node.dispatch('pointerdown', {
    button: 0,
    pointerType: 'mouse',
    buttons: 1,
    pointerId: 5,
    clientX: 100,
  });
  assert.equal((windowListeners.get('pointermove') || []).length, 1);
  assert.equal((windowListeners.get('pointerup') || []).length, 1);
  assert.equal((windowListeners.get('pointercancel') || []).length, 1);
  window.dispatch('pointermove', { clientX: 142, clientY: 10, pointerId: 5 });
  assert.equal(clip.start, 1);

  window.dispatch('pointercancel', { clientX: 142, clientY: 10, pointerId: 5 });
  assert.equal((windowListeners.get('pointermove') || []).length, 0);
  assert.equal((windowListeners.get('pointerup') || []).length, 0);
  assert.equal((windowListeners.get('pointercancel') || []).length, 0);
  assert.equal(changes, 1);
  window.dispatch('pointermove', { clientX: 400, clientY: 10, pointerId: 5 });
  assert.equal(clip.start, 1);
  timeline.destroy();
});

test('pointercancel termine un rognage comme un relâchement', () => {
  // The trim drag installs the same three listeners; its cancellation must
  // also remove them and freeze the edge at the last accepted value.
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 20, start: 2, inSec: 2, outSec: 6 });
  let changes = 0;
  const timeline = timelineFor(montage, { onChange: () => { changes += 1; } });
  disableSnap(timeline.element);
  const handle = handleNode(timeline.element, clip, 'end');

  handle.dispatch('pointerdown', {
    button: 0,
    pointerType: 'mouse',
    buttons: 1,
    pointerId: 6,
    clientX: 200,
  });
  window.dispatch('pointermove', { clientX: 242, clientY: 10, pointerId: 6 });
  assert.equal(clip.out, 7);

  window.dispatch('pointercancel', { clientX: 242, clientY: 10, pointerId: 6 });
  assert.equal((windowListeners.get('pointermove') || []).length, 0);
  assert.equal((windowListeners.get('pointerup') || []).length, 0);
  assert.equal((windowListeners.get('pointercancel') || []).length, 0);
  assert.equal(changes, 1);
  window.dispatch('pointermove', { clientX: 400, clientY: 10, pointerId: 6 });
  assert.equal(clip.out, 7);
  timeline.destroy();
});

test('pointercancel termine le scrub de la règle comme un relâchement', () => {
  // beginScrub seeks on pointerdown and pointermove and installs the three
  // window listeners. When the system cancels the pointer the scrub must stop
  // like on pointerup: the listeners go away and a later move no longer seeks.
  resetWorld();
  const montage = createMontage();
  const seeks = [];
  const timeline = timelineFor(montage, {
    onSeek: (seconds) => {
      seeks.push(seconds);
      montage.playhead = seconds;
    },
  });
  const ruler = timeline.element.querySelector('.montage-ruler');
  assert.ok(ruler, 'the ruler is rendered');
  ruler.dispatch('pointerdown', { button: 0, clientX: 84, clientY: 10, pointerId: 7 });
  assert.deepEqual(seeks, [2]);
  assert.equal(montage.playhead, 2);
  assert.equal((windowListeners.get('pointermove') || []).length, 1);
  assert.equal((windowListeners.get('pointerup') || []).length, 1);
  assert.equal((windowListeners.get('pointercancel') || []).length, 1);

  window.dispatch('pointermove', { clientX: 126, clientY: 10, pointerId: 7 });
  assert.deepEqual(seeks, [2, 3]);
  window.dispatch('pointercancel', { clientX: 126, clientY: 10, pointerId: 7 });
  assert.equal((windowListeners.get('pointermove') || []).length, 0);
  assert.equal((windowListeners.get('pointerup') || []).length, 0);
  assert.equal((windowListeners.get('pointercancel') || []).length, 0);
  window.dispatch('pointermove', { clientX: 210, clientY: 10, pointerId: 7 });
  assert.deepEqual(seeks, [2, 3]);
  assert.equal(montage.playhead, 3);

  // The lane background installs the same beginScrub listener.
  const lanes = timeline.element.querySelector('.montage-lanes');
  assert.ok(lanes, 'the lanes are rendered');
  lanes.dispatch('pointerdown', { button: 0, clientX: 168, clientY: 10, pointerId: 8 });
  assert.deepEqual(seeks, [2, 3, 4]);
  window.dispatch('pointercancel', { clientX: 168, clientY: 10, pointerId: 8 });
  assert.equal((windowListeners.get('pointermove') || []).length, 0);
  window.dispatch('pointermove', { clientX: 252, clientY: 10, pointerId: 8 });
  assert.deepEqual(seeks, [2, 3, 4]);
  assert.equal(montage.playhead, 4);
  timeline.destroy();
});

// --- 3. File import -------------------------------------------------------

test('le sélecteur de fichiers liste les extensions du modèle, pas des types MIME', () => {
  // The server checks the extension and often types .mkv/.flac as
  // application/octet-stream, so the picker must list every extension the
  // montage model accepts and no `type/...` value.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const accept = fileInput(timeline.element).getAttribute('accept');
  assert.ok(accept, 'accept attribute is set');
  const listed = accept.split(',').map((value) => value.trim());
  for (const extension of [...MONTAGE_FILE_EXTENSIONS.video, ...MONTAGE_FILE_EXTENSIONS.audio]) {
    assert.ok(listed.includes(`.${extension}`), `.${extension} is listed`);
  }
  assert.ok(!accept.includes('/'), 'no MIME type is listed');
  timeline.destroy();
});

test('un fichier est accepté sur son extension, pas sur son type MIME', async () => {
  // A .mkv is routinely typed application/octet-stream by the browser. Judging
  // it on the MIME type would refuse it even though the model accepts .mkv.
  // A successful import must also keep the source: no DELETE.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const file = fakeFile('clip.mkv', 'application/octet-stream', {
    durationSec: 4,
    videoWidth: 1280,
  });

  await pickFiles(timeline.element, [file]);
  await waitFor(() => montage.clips.length === 1, 'the .mkv clip to be added');
  assert.equal(montage.sources.length, 1);
  assert.equal(montage.sources[0].kind, 'video');
  assert.equal(montage.clips[0].track, 'video');
  assert.equal(deletes().length, 0);
  timeline.destroy();
});

test('un fichier au type MIME vidéo mais d’extension audio devient un son', async () => {
  // The extension wins over the MIME type: a .mp3 typed video/mp4 is an audio
  // source and lands on an audio lane.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const file = fakeFile('bande-son.mp3', 'video/mp4', {
    durationSec: 3,
    videoWidth: 1920,
  });

  await pickFiles(timeline.element, [file]);
  await waitFor(() => montage.clips.length === 1, 'the .mp3 clip to be added');
  assert.equal(montage.sources.length, 1);
  assert.equal(montage.sources[0].kind, 'audio');
  assert.equal(montage.clips[0].track, 'audio');
  assert.equal(deletes().length, 0);
  timeline.destroy();
});

test('un fichier refusé par son extension déclenche un toast d’erreur', async () => {
  // A MIME type says nothing about the content: a .txt typed video/mp4 is not
  // a montage media. It must be refused with the error toast, before any
  // upload starts.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const file = fakeFile('notes.txt', 'video/mp4', { durationSec: 5, videoWidth: 1280 });

  await pickFiles(timeline.element, [file]);
  const refused = toasts().find((toast) => toast.message === 'Ce format ne peut pas servir dans un montage.');
  assert.ok(refused, 'the refusal toast is shown');
  assert.equal(refused.error, true);
  assert.equal(uploadStarts().length, 0);
  assert.equal(montage.sources.length, 0);
  assert.equal(montage.clips.length, 0);
  timeline.destroy();
});

test('une vidéo dont les métadonnées n’ont pas d’image devient une source audio', async () => {
  // An .mp4 can hold sound only: videoWidth is 0, so the server must place it
  // on an audio lane instead of a video lane.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const file = fakeFile('sans-image.mp4', 'video/mp4', {
    durationSec: 5,
    videoWidth: 0,
  });

  await pickFiles(timeline.element, [file]);
  await waitFor(() => montage.clips.length === 1, 'the sound-only clip to be added');
  assert.equal(montage.sources.length, 1);
  assert.equal(montage.sources[0].kind, 'audio');
  assert.equal(montage.clips[0].track, 'audio');
  timeline.destroy();
});

// --- 4. Upload leaks ------------------------------------------------------

test('une timeline détruite pendant l’envoi supprime la source uploadée', async () => {
  // The editor closed while the bytes were on their way: the source must not
  // stay on the server, since no clip will ever reference it.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  finishGate = deferred();
  const file = fakeFile('ferme.mp4', 'video/mp4', { durationSec: 4, videoWidth: 1280 });

  await pickFiles(timeline.element, [file]);
  await waitFor(
    () => requests.some((request) => request.command === 'media_upload_finish'),
    'the upload to reach the finish call',
  );
  timeline.destroy();
  finishGate.resolve();

  await waitFor(() => deletes().length === 1, 'the orphan source DELETE');
  assert.deepEqual(deletes()[0].args.payload, {
    guildId: 'guild-1',
    method: 'DELETE',
    path: '/overlay/media-board/montage-sources/source-1',
    body: null,
  });
  assert.equal(montage.sources.length, 0);
  assert.equal(montage.clips.length, 0);
});

test('une timeline détruite pendant la lecture des métadonnées révoque et supprime la source', async () => {
  // The upload already answered with a sourceId and onResult is inside
  // localSource, waiting for loadedmetadata. destroy() now must take the
  // second "closed while the metadata was read" branch: revoke the object URL
  // and DELETE the temporary source. Unlike the previous test, the upload is
  // finished and only the metadata read is still open.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const metadataGate = deferred();
  const file = fakeFile('metadonnees.mp4', 'video/mp4', {
    durationSec: 4,
    videoWidth: 1280,
    gate: metadataGate,
  });

  await pickFiles(timeline.element, [file]);
  await waitFor(() => objectUrls.size === 1, 'the metadata read to start');
  timeline.destroy();
  assert.equal(montage.sources.length, 0);
  assert.equal(montage.clips.length, 0);
  metadataGate.resolve();

  await waitFor(() => deletes().length === 1, 'the DELETE after the metadata read');
  assert.deepEqual(deletes()[0].args.payload, {
    guildId: 'guild-1',
    method: 'DELETE',
    path: '/overlay/media-board/montage-sources/source-1',
    body: null,
  });
  assert.equal(revokedObjectUrls.length, 1);
  assert.equal(objectUrls.size, 0);
  assert.equal(montage.sources.length, 0);
  assert.equal(montage.clips.length, 0);
});

test('un flux illisible supprime la source uploadée', async () => {
  // Metadata could not be read: localSource returns null and the uploaded
  // source must be freed, with an error toast and no clip.
  resetWorld();
  const montage = createMontage();
  const timeline = timelineFor(montage);
  const file = fakeFile('illisible.mp4', 'video/mp4', {
    durationSec: 0,
    videoWidth: 1280,
  });

  await pickFiles(timeline.element, [file]);
  await waitFor(() => deletes().length === 1, 'the unreadable source DELETE');
  await waitFor(
    () =>
      toasts().some(
        (toast) => toast.message === 'Ce média n’a pas de flux lisible.',
      ),
    'the unreadable-media toast',
  );
  assert.equal(deletes()[0].args.payload.path, '/overlay/media-board/montage-sources/source-1');
  assert.equal(revokedObjectUrls.length, 1);
  assert.equal(montage.sources.length, 0);
  assert.equal(montage.clips.length, 0);
  timeline.destroy();
});

test('un montage plein supprime la source uploadée que le modèle refuse', async () => {
  // addSource refuses once MAX_SOURCES is reached: the just-uploaded source is
  // useless and must be deleted, and no clip may be added.
  resetWorld();
  const montage = createMontage();
  for (let index = 0; index < MAX_SOURCES; index += 1) {
    montage.sources.push({
      id: `source-filler-${index}`,
      itemId: `filler-${index}`,
      title: `Remplissage ${index}`,
      kind: 'audio',
      durationSec: 5,
      mediaUrl: `https://overlay.test/filler-${index}.mp3`,
    });
  }
  const timeline = timelineFor(montage);
  const file = fakeFile('refuse.mp4', 'video/mp4', { durationSec: 4, videoWidth: 1280 });

  await pickFiles(timeline.element, [file]);
  await waitFor(() => deletes().length === 1, 'the refused source DELETE');
  assert.equal(deletes()[0].args.payload.path, '/overlay/media-board/montage-sources/source-1');
  assert.equal(revokedObjectUrls.length, 1);
  assert.equal(montage.sources.length, MAX_SOURCES);
  assert.equal(montage.clips.length, 0);
  timeline.destroy();
});

// --- 5. setClipEdit -------------------------------------------------------

test('setClipEdit refusé renvoie false et ne change ni le modèle ni les pistes', () => {
  // speed 0.5 doubles the clip and would cover the next one: the model refuses
  // it. The public wrapper must return false and leave the rendered lanes
  // untouched (the sentinel and the existing clip node survive).
  resetWorld();
  const montage = createMontage();
  const source = addSource(montage, {
    itemId: 'board-video',
    title: 'Vidéo de test',
    kind: 'video',
    durationSec: 20,
    mediaUrl: 'https://overlay.test/video.mp4',
  });
  const first = addClip(montage, {
    sourceId: source.id,
    track: 'video',
    start: 0,
    inSec: 0,
    outSec: 4,
  });
  addClip(montage, { sourceId: source.id, track: 'video', start: 4, inSec: 0, outSec: 4 });
  const timeline = timelineFor(montage);
  const lanes = timeline.element.querySelector('.montage-lanes');
  const sentinel = fakeDocument.createElement('div');
  sentinel.className = 'sentinel';
  lanes.append(sentinel);
  const rendered = clipNode(timeline.element, first);

  assert.equal(timeline.setClipEdit(first.id, { speed: 0.5 }), false);
  assert.equal(first.edit, null);
  assert.equal(lanes.children.includes(sentinel), true);
  assert.equal(clipNode(timeline.element, first), rendered);
  timeline.destroy();
});

test('setClipEdit accepté renvoie true et repeint les pistes', () => {
  // speed 2 halves the clip: the model accepts it, so the lanes are redrawn.
  // The sentinel disappears (renderLanes replaced the children) and the new
  // clip node is narrower.
  resetWorld();
  const { montage, clip } = videoMontage({ durationSec: 20, start: 0, inSec: 0, outSec: 4 });
  const timeline = timelineFor(montage);
  const lanes = timeline.element.querySelector('.montage-lanes');
  const sentinel = fakeDocument.createElement('div');
  sentinel.className = 'sentinel';
  lanes.append(sentinel);
  const before = clipNode(timeline.element, clip);
  const widthBefore = Number.parseFloat(before.style.width);

  assert.equal(timeline.setClipEdit(clip.id, { speed: 2 }), true);
  assert.equal(clip.edit.speed, 2);
  assert.equal(lanes.children.includes(sentinel), false);
  const after = clipNode(timeline.element, clip);
  assert.ok(after, 'the clip is rendered again');
  assert.notEqual(after, before);
  assert.ok(Number.parseFloat(after.style.width) < widthBefore);
  timeline.destroy();
});
