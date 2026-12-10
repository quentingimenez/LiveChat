// Protège la carte « en cours de préparation » du board : un média dont l'item
// existe avant la fin de son téléchargement (`processing: true`) doit porter un
// indicateur sur sa vignette sans perdre sa lecture, et l'indicateur doit
// disparaître en place quand un rechargement renvoie l'item prêt, sans
// reconstruire la carte ni recharger sa vignette. Une carte restée au board
// alors que l'import de son nouveau média a échoué (`failed: true`) le dit à la
// place, sans spinner, et redevient normale quand son média est de nouveau
// prêt. L'infobulle (`data-tip`) et la description des lecteurs d'écran
// (`aria-description`) suivent l'état et partent avec lui. Le cas
// « processing absent » est le cas de non-régression : une carte prête ne
// change pas.
//
// Faux DOM minimal + transport Tauri simulé. Chaque fichier de test tourne dans
// son propre processus (node --test isole les fichiers), donc les globaux
// définis ici ne fuient pas dans les autres.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

class FakeNode {
  constructor(tag) {
    this.tagName = String(tag).toUpperCase();
    this.children = [];
    this.style = { setProperty() {}, getPropertyValue: () => '' };
    this.dataset = {};
    this.attributes = {};
    this.listeners = {};
    this.className = '';
    this.textContent = '';
    this.title = '';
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
    this.classList = fakeClassList();
  }

  append(...nodes) {
    for (const node of nodes) {
      if (node && typeof node === 'object') {
        node.parentElement = this;
      }
      this.children.push(node);
    }
  }

  appendChild(node) {
    this.append(node);
    return node;
  }

  insertBefore(node, reference) {
    const index = reference ? this.children.indexOf(reference) : -1;
    if (node && typeof node === 'object') {
      node.parentElement = this;
    }
    if (index < 0) {
      this.children.push(node);
    } else {
      this.children.splice(index, 0, node);
    }
    return node;
  }

  replaceChildren(...nodes) {
    for (const child of this.children) {
      child.parentElement = null;
    }
    this.children = [];
    this.append(...nodes);
  }

  remove() {
    if (!this.parentElement) {
      return;
    }
    const siblings = this.parentElement.children;
    const index = siblings.indexOf(this);
    if (index >= 0) {
      siblings.splice(index, 1);
    }
    this.parentElement = null;
  }

  contains(node) {
    for (let current = node; current; current = current.parentElement) {
      if (current === this) {
        return true;
      }
    }
    return false;
  }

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

  addEventListener(type, handler) {
    (this.listeners[type] ||= []).push(handler);
  }

  removeEventListener() {}

  dispatchEvent() {
    return true;
  }

  // The card's controls only need a click that reaches their listener with the
  // control itself as `currentTarget` (like a browser event).
  click() {
    const event = {
      type: 'click',
      target: this,
      currentTarget: this,
      detail: 1,
      clientX: 0,
      clientY: 0,
      shiftKey: false,
      ctrlKey: false,
      metaKey: false,
      defaultPrevented: false,
      preventDefault() {
        this.defaultPrevented = true;
      },
      stopPropagation() {},
    };
    for (const handler of this.listeners.click || []) {
      handler(event);
    }
  }

  closest(selector) {
    let node = this;
    while (node) {
      if (matches(node, selector)) return node;
      node = node.parentElement;
    }
    return null;
  }

  matches(selector) {
    return matches(this, selector);
  }

  querySelectorAll(selector) {
    const found = [];
    const walk = (node) => {
      for (const child of node.children || []) {
        if (child instanceof FakeNode && matches(child, selector)) {
          found.push(child);
        }
        walk(child);
      }
    };
    walk(this);
    return found;
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }

  focus() {}

  blur() {}

  scrollIntoView() {}

  scrollTo() {}

  getBoundingClientRect() {
    return { width: 0, height: 0, top: 0, left: 0 };
  }

  setPointerCapture() {}

  releasePointerCapture() {}

  // Real DOM `textContent`: the node's own text plus every descendant's. The
  // board's processing label is a span around a text node.
  get textContent() {
    let text = this._ownText || '';
    for (const child of this.children) {
      if (child && typeof child === 'object') {
        text += child.textContent || '';
      }
    }
    return text;
  }

  set textContent(value) {
    this._ownText = String(value);
    this.children = [];
  }

  get firstElementChild() {
    return this.children.find((child) => child instanceof FakeNode) || null;
  }

  get lastElementChild() {
    for (let index = this.children.length - 1; index >= 0; index -= 1) {
      if (this.children[index] instanceof FakeNode) {
        return this.children[index];
      }
    }
    return null;
  }
}

function fakeClassList() {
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
    contains: (value) => names.has(value),
  };
}

// Selectors the board's render path (and this test) use: `.class`, `.a.b`,
// `tag`, and `[attribute]` on the same compound. Comma groups are tried one by
// one. Descendant combinators only appear for settings copy, which this fake
// board never contains.
function matches(node, selector) {
  return String(selector)
    .split(',')
    .map((group) => group.trim())
    .filter(Boolean)
    .some((group) => matchesCompound(node, group));
}

function matchesCompound(node, selector) {
  let rest = selector;
  const tag = /^[a-zA-Z][\w-]*/.exec(rest);
  if (tag) {
    if (node.tagName !== tag[0].toUpperCase()) {
      return false;
    }
    rest = rest.slice(tag[0].length);
  }
  for (const found of rest.matchAll(/\.([\w-]+)/g)) {
    const classes = String(node.className).split(/\s+/);
    if (!node.classList.contains(found[1]) && !classes.includes(found[1])) {
      return false;
    }
  }
  for (const found of rest.matchAll(/\[([\w-]+)(?:="([^"]*)")?\]/g)) {
    const value = node.getAttribute(found[1]);
    if (value === null || (found[2] !== undefined && value !== found[2])) {
      return false;
    }
  }
  return true;
}

const view = new FakeNode('main');
view.className = 'view';

// Transport Tauri simulé : le board demande ses réglages au chargement et le
// clic de lecture passe par `media_board_trigger`.
const calls = [];

globalThis.window = globalThis;
globalThis.Node = FakeNode;
globalThis.document = {
  getElementById: (id) => (id === 'view' ? view : new FakeNode('div')),
  querySelector: () => null,
  querySelectorAll: () => [],
  createElement: (tag) => new FakeNode(tag),
  createElementNS: (namespace, tag) => new FakeNode(tag),
  createTextNode: (text) => {
    const node = new FakeNode('#text');
    node.textContent = String(text);
    return node;
  },
  createRange: () => ({ selectNodeContents() {}, getBoundingClientRect: () => ({ width: 0 }) }),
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
  unobserve() {}
  disconnect() {}
};
globalThis.IntersectionObserver = class {
  observe() {}
  unobserve() {}
  disconnect() {}
};
globalThis.MutationObserver = class {
  observe() {}
  disconnect() {}
};
Object.defineProperty(globalThis, 'navigator', {
  configurable: true,
  value: {
    userAgent: 'node',
    language: 'fr',
    languages: ['fr'],
    clipboard: { writeText: async () => {} },
  },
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
globalThis.window.__TAURI_INTERNALS__ = {
  invoke: async (command, args) => {
    calls.push({ command, args });
    if (command === 'settings_get') {
      return {};
    }
    // Pas de réponse de lecture : le test vérifie l'ordre envoyé, pas la file.
    return null;
  },
  transformCallback: () => 1,
};

const { state } = await import('../../web/app/core/state.js');
const { renderView } = await import('../../web/app/views/view.js');

// Les réglages d'appareil lus au chargement du board se posent en microtâche :
// on les laisse passer avant de rendre, pour que les tests restent déterministes.
await new Promise((resolve) => setImmediate(resolve));

function videoItem(overrides = {}) {
  return {
    id: 'media-1',
    title: 'Extrait progressif',
    favorite: false,
    createdByName: 'Test',
    createdAt: '2026-11-30T10:00:00.000Z',
    media: {
      kind: 'video',
      durationSec: 42,
      width: 1280,
      height: 720,
      sourceUrl: 'https://example.com/extrait.mp4',
    },
    mediaUrl: 'https://media.test/media-1.mp4?exp=4102444800',
    ...overrides,
  };
}

function resetState(items) {
  state.page = 'guild';
  state.activeGuildId = 'g1';
  state.tab = 'board';
  state.info = {
    guild: { id: 'g1', name: 'Guilde test', role: 'member', settings: {} },
    member: { id: 'm1', displayName: 'Test' },
    permissions: {
      viewBoard: true,
      viewQueue: true,
      play: true,
      addMedia: true,
      manageGuild: false,
      admin: false,
    },
  };
  state.infoLoaded = true;
  state.items = items;
  state.itemsLoaded = true;
  state.itemsError = null;
  state.queue = { playing: null, pending: [], at: 0 };
  state.queueLoaded = true;
  state.members = [];
  state.devices = [];
  state.invites = [];
  state.auditEntries = [];
  state.bindings = {};
  state.profile = { displayName: 'Test', avatar: null };
  state.guilds = [{ membership: { guildId: 'g1', guildName: 'Guilde test' } }];
  state.selecting = false;
  state.selection = new Set();
  state.search = '';
  state.kind = 'all';
  state.filters = { favorites: false, shortcut: false, author: '', source: '', duration: '', sort: 'newest' };
  view.scrollTop = 0;
}

function flush() {
  return new Promise((resolve) => setImmediate(resolve));
}

test('une carte en préparation garde sa lecture et perd l’indicateur au rechargement', async () => {
  resetState([videoItem({ processing: true })]);
  renderView();

  const card = view.querySelector('.card');
  assert.ok(card, 'la carte est rendue');
  const thumb = card.querySelector('.thumb');
  assert.ok(thumb, 'la vignette est rendue');

  const mark = thumb.querySelector('.card-processing');
  assert.ok(mark, 'la vignette signale la préparation');
  assert.equal(mark.getAttribute('aria-hidden'), 'true');
  assert.doesNotMatch(mark.className, /\bis-failed\b/, 'une préparation n’est pas un échec');
  // Inline elements of the strip (a browser refuses an element without a tag).
  assert.equal(mark.querySelector('.card-processing-spinner').tagName, 'SPAN');
  assert.equal(mark.querySelector('.card-processing-label').tagName, 'SPAN');
  assert.equal(mark.querySelector('.card-processing-label').textContent, 'En cours…');

  // Rendered again in the same state, the mark stays: its spinner does not
  // start its turn over on every board render.
  renderView();
  assert.equal(thumb.querySelector('.card-processing'), mark, 'le bandeau garde son nœud');
  assert.equal(
    thumb.getAttribute('aria-label'),
    'Détails de Extrait progressif (média en cours de préparation)',
    'le bouton de la vignette porte l’état pour les lecteurs d’écran',
  );
  // The board's tooltip reads `data-tip`, screen readers `aria-description`.
  assert.match(
    thumb.getAttribute('data-tip'),
    /en cours de préparation/i,
    'l’infobulle de la vignette explique la préparation',
  );
  assert.equal(thumb.getAttribute('aria-description'), thumb.getAttribute('data-tip'));

  const play = card.querySelector('.play');
  assert.ok(play, 'le bouton de lecture reste rendu');
  assert.equal(play.disabled, false, 'la préparation ne désactive pas la lecture');

  play.click();
  await flush();
  const triggers = calls.filter((call) => call.command === 'media_board_trigger');
  assert.equal(triggers.length, 1, 'un clic sur Jouer envoie bien une lecture');
  assert.equal(triggers[0].args.payload.itemId, 'media-1');
  assert.equal(triggers[0].args.payload.guildId, 'g1');
  assert.equal(triggers[0].args.payload.trigger, 'ui');

  // Rechargement de board : le même item revient prêt.
  state.items = [videoItem()];
  renderView();

  const reloaded = view.querySelector('.card');
  assert.equal(reloaded, card, 'la carte garde son nœud');
  assert.equal(reloaded.querySelector('.thumb'), thumb, 'la vignette n’est pas reconstruite');
  assert.equal(thumb.querySelector('.card-processing'), null, 'l’indicateur disparaît');
  assert.equal(thumb.getAttribute('aria-label'), 'Détails de Extrait progressif');
  assert.equal(thumb.getAttribute('data-tip'), null, 'l’infobulle de préparation disparaît aussi');
  assert.equal(thumb.getAttribute('aria-description'), null);
});

test('une carte dont l’import a échoué le dit, sans spinner, puis redevient normale', () => {
  resetState([videoItem({ processing: true })]);
  renderView();
  const card = view.querySelector('.card');
  const thumb = card.querySelector('.thumb');
  assert.ok(thumb.querySelector('.card-processing-spinner'), 'en préparation, le spinner tourne');

  // The server's announcement: the card stays on the board, its media failed.
  state.items = [videoItem({ failed: true })];
  renderView();
  assert.equal(view.querySelector('.card'), card, 'la carte garde son nœud');
  const mark = thumb.querySelector('.card-processing');
  assert.ok(mark, 'la vignette signale l’échec');
  assert.match(mark.className, /\bis-failed\b/);
  assert.equal(mark.getAttribute('aria-hidden'), 'true');
  assert.equal(mark.querySelector('.card-processing-spinner'), null, 'plus de spinner : rien n’est en cours');
  assert.equal(mark.querySelector('.card-processing-label').textContent, 'Import échoué');
  assert.equal(thumb.getAttribute('aria-label'), 'Détails de Extrait progressif (import échoué)');
  // The tip says what to do, not again what the mark already says.
  assert.equal(thumb.getAttribute('data-tip'), 'Supprime-le ou importe-le à nouveau.');
  assert.doesNotMatch(thumb.getAttribute('data-tip'), /échou|abouti|import de ce média/i);
  assert.equal(
    thumb.getAttribute('aria-description'),
    'Supprime-le ou importe-le à nouveau.',
    'les lecteurs d’écran entendent quoi faire, plus la préparation',
  );
  assert.ok(card.querySelector('.play'), 'la carte garde ses actions');

  // Its media replaced again, and ready this time.
  state.items = [videoItem()];
  renderView();
  assert.equal(thumb.querySelector('.card-processing'), null, 'le bandeau disparaît');
  assert.equal(thumb.getAttribute('aria-label'), 'Détails de Extrait progressif');
  assert.equal(thumb.getAttribute('data-tip'), null);
  assert.equal(thumb.getAttribute('aria-description'), null);
});

test('une carte prête n’affiche aucun indicateur de préparation', () => {
  resetState([videoItem({ id: 'media-2' })]);
  renderView();

  const card = view.querySelector('.card');
  assert.ok(card, 'la carte est rendue');
  const thumb = card.querySelector('.thumb');
  assert.equal(thumb.querySelector('.card-processing'), null);
  assert.equal(thumb.getAttribute('aria-label'), 'Détails de Extrait progressif');
  assert.equal(thumb.getAttribute('data-tip'), null);
  const play = card.querySelector('.play');
  assert.ok(play, 'la lecture reste disponible');
  assert.equal(play.disabled, false);
});

// The spinner is pure CSS: this fake DOM has no layout engine, so the reduced
// motion rule is pinned at the source, like the board's other CSS invariants.
test('le spinner de préparation est lisible, sans clic et sans rotation réduite', () => {
  const css = readFileSync(new URL('../../web/app/styles/board.css', import.meta.url), 'utf8');
  const rule = (selector) => {
    const start = css.indexOf(`${selector} {`);
    assert.notEqual(start, -1, `règle absente : ${selector}`);
    const open = css.indexOf('{', start);
    const close = css.indexOf('}', open);
    return css.slice(open + 1, close);
  };

  assert.match(rule('.card-processing'), /pointer-events:\s*none/, 'le bandeau ne prend aucun clic');
  assert.match(rule('.card-processing'), /color:\s*var\(--text\)/, 'le libellé garde le contraste du texte fort');
  assert.match(rule('.card-processing.is-failed'), /color:\s*var\(--red-text\)/, 'un import échoué se lit en rouge');
  assert.match(rule('.card-processing-spinner'), /animation:\s*pending-spin 700ms linear infinite/);
  assert.match(
    css,
    /@media \(prefers-reduced-motion: reduce\) \{\s*:root:not\(\.force-motion\) \.card-processing-spinner \{\s*animation: none;\s*\}\s*\}/,
    'la rotation est coupée quand l’utilisateur refuse le mouvement',
  );
});
