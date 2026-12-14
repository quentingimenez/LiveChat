// Soundboard tab — every state the view can be in, and what each one draws.
//
// What this file protects, over views/soundboard.js and a recorder in place
// of the shell (helpers/soundboard-harness.mjs):
//  - the first paint uses the default view: the member's own order, no
//    search, no favorites filter;
//  - the stylesheet (styles/soundboard.css) and the view agree: every class
//    and every state class it styles is drawn by one of the tab's states;
//  - every control has an accessible name, every icon-only button a tooltip,
//    every icon a shape;
//  - loading, a failed first read (with its retry), a failed refresh (the
//    sounds stay, with a banner), a refused member, an empty soundboard and
//    a search without result each say what is going on and what to do;
//  - the control room bar says what plays, for how long, paused or not, how
//    many sounds overlap and how they mix;
//  - the status line counts the sounds, those the server still prepares, the
//    failures and the lost shortcuts (singular and plural); a pending sound
//    reads « en préparation », never as a download to this device;
//  - sections and pads show their names, counts, durations, volumes,
//    favorites, shortcuts (lost or not) and pictures.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness, httpError, soundboardBody } from './helpers/soundboard-harness.mjs';

const harness = await createSoundboardHarness();
after(() => harness.done());
const { shell, emit, state, view, viewRoot, open, mount, setGuild, settle, settleMany, dialogRoot, pads, pad, section, detailPart, toastMessages, menuItems } = harness;
const { closeContextMenu } = await import('../../web/app/core/contextmenu.js');
const { icon } = await import('../../web/app/core/dom.js');
// The engine settings name the mix modes: the tab says it in the same words.
const { MODE_OPTIONS } = await import('../../web/app/core/sound-engine.js');
const modeLabel = (value) => MODE_OPTIONS.find((option) => option.value === value).label;
// The window loads every view before painting: the board registers the
// shared icons (star, edit, settings…) the soundboard draws too.
await import('../../web/app/views/board.js');

beforeEach(async () => {
  await harness.reset();
  closeContextMenu();
});

// --- Helpers -----------------------------------------------------------------

function nodesOf(root) {
  const found = [];
  const walk = (node) => {
    found.push(node);
    for (const child of node.children || []) {
      if (child && typeof child === 'object' && child.tagName && child.tagName !== '#TEXT') {
        walk(child);
      }
    }
  };
  walk(root);
  return found;
}

// The sound's window lives in the body, next to the dialogs and menus.
const roots = () => [viewRoot, harness.detailWindow(), dialogRoot(), document.body.querySelector('.ctx-menu')].filter(Boolean);
const allNodes = () => roots().flatMap(nodesOf);
const attr = (node, name) => {
  const value = node.getAttribute(name);
  if (value !== null && value !== '') {
    return value;
  }
  return typeof node[name] === 'string' && node[name] !== '' ? node[name] : null;
};
const iconPath = (name) => icon(name).firstElementChild.getAttribute('d');
const classesOf = (node) => String(node.className || '').split(/\s+/).filter(Boolean);

function accessibleName(node) {
  const label = attr(node, 'aria-label');
  if (label && label.trim()) {
    return label.trim();
  }
  if (node.tagName === 'BUTTON') {
    const text = node.textContent.trim();
    if (text) {
      return text;
    }
  }
  for (let parent = node.parentElement; parent; parent = parent.parentElement) {
    if (parent.tagName === 'LABEL') {
      const text = parent.textContent.trim();
      if (text) {
        return text;
      }
    }
  }
  return null;
}

const LOST_SOUND = { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' };
const LOST_RANDOM = { accelerator: 'Ctrl+Alt+M', source: 'soundboard_category', categoryId: 'c-m', reason: 'conflict', winner: 'shortcut' };

// The default soundboard with an empty third category and a sound with a
// picture.
function richBody() {
  const body = soundboardBody();
  body.categories.push({ id: 'c-x', name: 'Vide', position: 2, randomAccelerator: null });
  body.entries[1].item.artwork = { url: 'https://cdn.example/bruh.jpg' };
  return body;
}

function deferred() {
  let resolve;
  const promise = new Promise((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function key(keyName, keyCode, modifiers = {}) {
  window.dispatch('keydown', { key: keyName, keyCode, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, ...modifiers });
}

// Drives the tab through its states and calls `visit(name)` at each one.
async function walkStates(visit) {
  // « Éclat de rire » is a media whose import failed on the server.
  shell.body = () => {
    const body = richBody();
    body.entries.find((entry) => entry.itemId === 's-loose').item.failed = true;
    return body;
  };
  await open();
  emit('overlay://shortcut-conflicts', [LOST_SOUND, LOST_RANDOM]);
  emit('overlay://soundboard-cache', { items: { 's-bruh': 'pending', 's-door': 'failed', 's-loose': 'failed' } });
  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 1500, durationMs: 3000, paused: false }], mode: 'cut' });
  await settle();
  await visit('board, playing');
  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 1500, durationMs: 3000, paused: true }], mode: 'overlap' });
  await visit('board, paused');

  await harness.openDetail('s-boom');
  await visit('sound window of a lost favorite');
  detailPart('.sb-shortcut').click();
  await settle();
  await visit('sound window, recording a shortcut');
  key('Escape', 27);
  await settle();
  detailPart('.hp-back').click();
  await harness.closed();
  await harness.openDetail('s-bruh');
  await visit('sound window of a sound without shortcut');
  detailPart('.hp-back').click();
  await harness.closed();

  viewRoot.querySelector('.sb-lost').click();
  await settle();
  await visit('lost shortcuts dialog');
  dialogRoot().querySelector('.actions').querySelector('button').click();

  viewRoot.querySelector('.sb-new-category').click();
  await settle();
  await visit('new category');
  dialogRoot().replaceChildren();

  pad('s-door').dispatch('contextmenu', { clientX: 10, clientY: 10 });
  await visit('sound menu');
  closeContextMenu();
  section('c-m').querySelector('.sb-section-more').dispatch('click', { clientX: 10, clientY: 10 });
  await visit('category menu');
  menuItems()
    .find((entry) => entry.label === 'Changer le raccourci aléatoire')
    .node.click();
  await settle();
  await visit('recording a category shortcut');
  key('Escape', 27);
  await settle();

  await open({ guestMode: true });
  await visit('read-only session');

  const pending = deferred();
  shell.routes.set('GET /overlay/soundboard', () => pending.promise);
  await open();
  await visit('loading');
  pending.resolve({ ok: true, status: 200, body: soundboardBody() });
  await settleMany();

  shell.routes.set('GET /overlay/soundboard', httpError(500, 'internal'));
  await open();
  await visit('first read failed');

  shell.routes.clear();
  await open();
  shell.routes.set('GET /overlay/soundboard', httpError(500, 'internal'));
  emit('overlay://soundboard-changed', { guildId: '111' });
  // The re-read waits for the hints in a row to end.
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settleMany();
  assert.ok(viewRoot.querySelector('.is-stale'), 'the walk reaches the failed refresh');
  await visit('refresh failed');

  shell.routes.clear();
  shell.body = () => ({ guildId: '111', categories: [], entries: [], limits: { categories: 50 } });
  await open();
  await visit('empty soundboard');

  shell.body = soundboardBody;
  await open();
  const field = viewRoot.querySelector('.sb-search');
  field.value = 'zzz';
  field.dispatch('input');
  await visit('search without result');

  await open({ role: 'guest', guestMode: true });
  await visit('guest');
}

// --- First paint -----------------------------------------------------------------

// Keep this test first: it paints before any reset of the view options.
test('the first paint shows the member’s own order, unfiltered', async () => {
  setGuild();
  mount();
  await settleMany();
  assert.equal(viewRoot.querySelector('.sb-sort').value, 'custom');
  assert.equal(viewRoot.querySelector('.sb-search').value, '');
  assert.equal(viewRoot.querySelector('.sb-favorites').getAttribute('aria-pressed'), 'false');
  assert.equal(pads().length, 4, 'nothing is filtered out');
  assert.equal(pad('s-boom').getAttribute('draggable'), 'true', 'the own order can be dragged');
});

// --- Stylesheet, names and icons -------------------------------------------------

test('every class the stylesheet gives the soundboard is drawn by one of its states', async () => {
  const css = readFileSync(new URL('../../web/app/styles/soundboard.css', import.meta.url), 'utf8');
  const styled = new Set(css.match(/\.sb-[a-z0-9-]+/g).map((name) => name.slice(1)));
  const drawn = new Set();
  await walkStates(() => {
    for (const node of allNodes()) {
      classesOf(node).forEach((name) => drawn.add(name));
    }
  });
  const missing = [...styled].filter((name) => !drawn.has(name));
  assert.deepEqual(missing, [], `styled but never drawn: ${missing.join(', ')}`);
});

test('every state class of the stylesheet is reached on a soundboard element', async () => {
  const css = readFileSync(new URL('../../web/app/styles/soundboard.css', import.meta.url), 'utf8');
  const stateClasses = new Set(css.match(/\.(?:is|has)-[a-z0-9-]+/g).map((name) => name.slice(1)));
  // Drag marks are reached by soundboard-dragdrop.test.mjs.
  for (const name of ['is-dragging', 'is-drop-before', 'is-drop-after', 'is-drop-into']) {
    stateClasses.delete(name);
  }
  const reached = new Set();
  await walkStates(() => {
    for (const node of allNodes()) {
      const names = classesOf(node);
      if (names.some((name) => name.startsWith('sb-') || name === 'soundboard')) {
        names.forEach((name) => reached.add(name));
      }
    }
  });
  const missing = [...stateClasses].filter((name) => !reached.has(name));
  assert.deepEqual(missing, [], `styled but never reached: ${missing.join(', ')}`);
});

test('every control has an accessible name in every state', async () => {
  const unnamed = new Set();
  await walkStates((name) => {
    for (const node of allNodes()) {
      if (['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA'].includes(node.tagName) && !accessibleName(node)) {
        unnamed.add(`${name}: ${node.tagName.toLowerCase()}.${classesOf(node).join('.')}`);
      }
    }
  });
  assert.deepEqual([...unnamed], []);
});

test('every icon-only button has a tooltip', async () => {
  const silent = new Set();
  await walkStates((name) => {
    for (const node of allNodes()) {
      if (node.tagName === 'BUTTON' && node.textContent.trim() === '' && !attr(node, 'title')) {
        silent.add(`${name}: button.${classesOf(node).join('.')}`);
      }
    }
  });
  assert.deepEqual([...silent], []);
});

test('every icon drawn has a shape', async () => {
  const blank = new Set();
  await walkStates((name) => {
    for (const node of allNodes()) {
      if (node.tagName === 'SVG' && classesOf(node).includes('icon')) {
        const path = node.firstElementChild;
        if (!path || !path.getAttribute('d')) {
          blank.add(`${name}: icon in ${classesOf(node.parentElement).join('.')}`);
        }
      }
    }
  });
  assert.deepEqual([...blank], []);
});

// --- Loading and failures ---------------------------------------------------------

test('while the soundboard loads, placeholders say so', async () => {
  const pending = deferred();
  shell.routes.set('GET /overlay/soundboard', () => pending.promise);
  await open();
  const skeleton = viewRoot.querySelector('.sb-skeleton');
  assert.ok(skeleton);
  assert.equal(skeleton.getAttribute('role'), 'status');
  assert.equal(skeleton.getAttribute('aria-busy'), 'true');
  assert.equal(skeleton.querySelector('.sr-only').textContent, 'Chargement de la soundboard…');
  const placeholders = skeleton.querySelectorAll('.is-skeleton');
  assert.equal(placeholders.length, 8);
  assert.ok(placeholders.every((node) => node.getAttribute('aria-hidden') === 'true'));
  pending.resolve({ ok: true, status: 200, body: soundboardBody() });
  await settleMany();
  assert.equal(viewRoot.querySelector('.sb-skeleton'), null);
  assert.equal(pads().length, 4);
});

test('a failed first read says why and reads again on demand', async () => {
  shell.routes.set('GET /overlay/soundboard', httpError(500, 'internal'));
  await open();
  assert.equal(pads().length, 0);
  assert.equal(viewRoot.querySelector('h2').textContent, 'Soundboard indisponible');
  const message = viewRoot.querySelector('p').textContent;
  assert.ok(message.length > 0, 'the reason is shown');
  shell.routes.clear();
  const retry = viewRoot.querySelector('button');
  assert.equal(retry.textContent, 'Réessayer');
  retry.click();
  await settleMany();
  assert.equal(pads().length, 4);
  assert.equal(shell.calls.filter((call) => call.method === 'GET').length, 2);
});

test('a failed refresh keeps the sounds with a banner and a retry', async () => {
  await open();
  shell.routes.set('GET /overlay/soundboard', httpError(500, 'internal'));
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settleMany();
  assert.equal(pads().length, 4, 'the sounds stay');
  const banner = viewRoot.querySelector('.is-stale');
  assert.ok(banner);
  assert.equal(banner.getAttribute('role'), 'status');
  assert.match(banner.textContent, /Impossible d’actualiser la soundboard/);
  shell.routes.clear();
  assert.equal(banner.querySelector('button').textContent, 'Réessayer');
  banner.querySelector('button').click();
  await settleMany();
  assert.equal(viewRoot.querySelector('.is-stale'), null);
  assert.equal(shell.calls.filter((call) => call.method === 'GET').length, 3);
});

test('a member refused by the server is told why, a guest is told who may use it', async () => {
  shell.routes.set('GET /overlay/soundboard', httpError(403, 'forbidden'));
  await open();
  const refused = viewRoot.querySelector('.sb-unavailable');
  assert.ok(refused);
  assert.equal(refused.querySelector('h2').textContent, 'Soundboard réservée aux membres');
  const paragraphs = refused.querySelectorAll('p').map((node) => node.textContent);
  assert.equal(paragraphs.length, 2, 'the refusal and who may use it');
  assert.match(paragraphs[1], /admin de la guilde/);

  shell.routes.clear();
  await open({ role: 'guest', guestMode: true });
  const guest = viewRoot.querySelector('.sb-unavailable').querySelectorAll('p').map((node) => node.textContent);
  assert.equal(guest.length, 1, 'no refusal for a guest: the server was never asked');
  assert.match(guest[0], /admin de la guilde/);
});

// --- Empty and filtered -------------------------------------------------------------

test('an empty soundboard invites the member to add sounds', async () => {
  shell.body = () => ({ guildId: '111', categories: [], entries: [], limits: { categories: 50 } });
  await open();
  const empty = viewRoot.querySelector('.sb-empty');
  assert.equal(empty.querySelector('h2').textContent, 'Ta soundboard est vide');
  assert.match(empty.querySelector('p').textContent, /aucun média de la guilde/);
  assert.match(empty.querySelector('p').textContent, /apparaît ici/);
  // Nothing to add: the soundboard fills itself from the board.
  assert.equal(empty.querySelector('button'), null);

  await open({ guestMode: true });
  assert.ok(viewRoot.querySelector('.sb-empty'));
  assert.equal(viewRoot.querySelector('.sb-empty').querySelector('button'), null);
});

test('a search without result offers to show everything again', async () => {
  await open();
  viewRoot.querySelector('.sb-favorites').click();
  const field = viewRoot.querySelector('.sb-search');
  field.value = 'zzz';
  field.dispatch('input');
  assert.equal(pads().length, 0);
  assert.equal(viewRoot.querySelector('.sb-body').querySelector('h2').textContent, 'Aucun son trouvé');
  assert.match(viewRoot.querySelector('.sb-body').querySelector('p').textContent, /recherche/);
  const reset = viewRoot.querySelector('.sb-body').querySelector('button');
  assert.equal(reset.textContent, 'Tout afficher');
  reset.click();
  await settle();
  assert.equal(pads().length, 4, 'search and favorites are both cleared');
  assert.equal(viewRoot.querySelector('.sb-search').value, '');
  assert.equal(viewRoot.querySelector('.sb-favorites').getAttribute('aria-pressed'), 'false');
});

test('the favorites chip says whether it filters', async () => {
  await open();
  const chip = viewRoot.querySelector('.sb-favorites');
  assert.ok(!chip.classList.contains('is-active'));
  chip.click();
  assert.ok(chip.classList.contains('is-active'));
  assert.equal(chip.getAttribute('aria-pressed'), 'true');
  chip.click();
  assert.ok(!chip.classList.contains('is-active'));
  assert.equal(chip.getAttribute('aria-pressed'), 'false');
});

// --- Control room bar ------------------------------------------------------------

test('the control room bar says what plays, for how long, and how sounds mix', async () => {
  await open();
  const bar = viewRoot.querySelector('.sb-transport');
  assert.equal(bar.getAttribute('role'), 'group');
  assert.equal(bar.getAttribute('aria-label'), 'Lecture de la soundboard');
  const text = (selector) => bar.querySelector(selector).textContent;
  assert.equal(text('.sb-now-title'), 'Aucun son en cours');
  assert.equal(text('.sb-now-time'), 'Clique sur un son pour le jouer dans ton micro.');
  assert.equal(text('.sb-now-count'), '');
  assert.ok(!bar.classList.contains('is-live'));
  assert.equal(viewRoot.querySelector('.sb-mode').textContent, modeLabel('cut'));
  // The dot and the progress bar repeat what the text says.
  assert.equal(bar.querySelector('.sb-now-dot').getAttribute('aria-hidden'), 'true');
  assert.equal(bar.querySelector('.sb-now-bar').getAttribute('aria-hidden'), 'true');

  emit('overlay://soundboard-playback', {
    playing: [
      { itemId: 's-boom', positionMs: 61500, durationMs: 123000, paused: false },
      { itemId: 's-bruh', positionMs: 0, durationMs: 1000, paused: false },
    ],
    mode: 'overlap',
  });
  assert.ok(bar.classList.contains('is-live'));
  assert.ok(!bar.classList.contains('is-paused'));
  assert.equal(text('.sb-now-count'), '+1');
  assert.equal(viewRoot.querySelector('.sb-mode').textContent, modeLabel('overlap'));
  const pause = bar.querySelector('[data-action="pause_toggle"]');
  assert.equal(pause.getAttribute('aria-label'), 'Pause');
  assert.equal(pause.title, 'Pause');
  assert.equal(pause.firstElementChild.firstElementChild.getAttribute('d'), iconPath('pause'));

  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 1500, durationMs: 3000, paused: true }], mode: 'cut' });
  assert.match(text('.sb-now-title'), /Vine boom/);
  assert.equal(text('.sb-now-time'), '0:02 / 0:03 · en pause');
  assert.equal(text('.sb-now-count'), '');
  assert.ok(bar.classList.contains('is-paused'));
  assert.ok(!bar.classList.contains('is-live'));
  assert.equal(bar.querySelector('.sb-now-fill').style.transform, 'scaleX(0.5)');
  assert.equal(pause.getAttribute('aria-label'), 'Reprendre');
  assert.equal(pause.title, 'Reprendre');
  assert.equal(pause.firstElementChild.firstElementChild.getAttribute('d'), iconPath('play'));

  emit('overlay://soundboard-playback', { playing: [{ itemId: 'gone', positionMs: 1000, durationMs: 4000, paused: false }], mode: 'cut' });
  assert.equal(text('.sb-now-title'), 'Son hors de cette soundboard');
  assert.equal(text('.sb-now-time'), '0:01 / 0:04');
  assert.equal(bar.querySelector('.sb-now-fill').style.transform, 'scaleX(0.25)');

  emit('overlay://soundboard-playback', { playing: [], mode: 'cut' });
  assert.equal(bar.querySelector('.sb-now-fill').style.transform, 'scaleX(0)');
});

test('the transport buttons are named for what they do', async () => {
  await open();
  const names = viewRoot
    .querySelector('.sb-transport-buttons')
    .querySelectorAll('button')
    .map((node) => [node.dataset.action, node.getAttribute('aria-label'), node.title || node.getAttribute('title')]);
  assert.deepEqual(names, [
    ['previous', 'Son précédent', 'Son précédent'],
    ['pause_toggle', 'Pause', 'Pause'],
    ['stop', 'Arrêter les sons', 'Arrêter les sons'],
    ['replay', 'Rejouer le dernier son', 'Rejouer le dernier son'],
    ['next', 'Son suivant', 'Son suivant'],
    ['random', 'Son aléatoire de toute la soundboard', 'Son aléatoire de toute la soundboard'],
  ]);
  const icons = viewRoot
    .querySelector('.sb-transport-buttons')
    .querySelectorAll('button')
    .map((node) => node.firstElementChild.firstElementChild.getAttribute('d'));
  assert.deepEqual(icons, ['skip-back', 'pause', 'stop', 'replay', 'skip-forward', 'shuffle'].map(iconPath));
});

test('an engine refusal of a transport button is a toast', async () => {
  await open();
  shell.answers.set('soundboard_stop', 'no_engine');
  viewRoot.querySelector('[data-action="stop"]').click();
  await settleMany(3);
  assert.equal(toastMessages().length, 1);
});

// --- Status line -----------------------------------------------------------------------

test('the sound count is singular for one sound and has no cap', async () => {
  shell.body = () => {
    const body = soundboardBody();
    return { ...body, entries: body.entries.slice(0, 1) };
  };
  await open();
  const count = viewRoot.querySelector('.sb-count');
  assert.equal(count.textContent, '1 son');
  assert.ok(!count.textContent.includes('/'), 'no cap shown');
});

test('the status line counts sounds, sounds in preparation, failures and lost shortcuts', async () => {
  await open();
  const count = viewRoot.querySelector('.sb-count');
  assert.equal(count.textContent, '4 sons');
  assert.equal(count.getAttribute('title'), 'Médias du board qui ont un son');
  const cache = viewRoot.querySelector('.sb-cache');
  assert.equal(cache.getAttribute('role'), 'status');
  assert.equal(cache.textContent, '');
  assert.equal(viewRoot.querySelector('.sb-lost'), null);

  emit('overlay://soundboard-cache', { items: { 's-bruh': 'pending' } });
  assert.equal(viewRoot.querySelector('.sb-cache').textContent, '1 son en préparation');
  emit('overlay://soundboard-cache', { items: { 's-bruh': 'pending', 's-door': 'pending', 's-boom': 'failed' } });
  assert.equal(viewRoot.querySelector('.sb-cache').textContent, '2 sons en préparation, 1 indisponible');
  emit('overlay://soundboard-cache', { items: { 's-door': 'failed', 's-boom': 'failed' } });
  assert.equal(viewRoot.querySelector('.sb-cache').textContent, '2 indisponibles');

  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  assert.equal(viewRoot.querySelector('.sb-lost').textContent, '1 raccourci inactif');
  emit('overlay://shortcut-conflicts', [LOST_SOUND, LOST_RANDOM]);
  await settle();
  assert.equal(viewRoot.querySelector('.sb-lost').textContent, '2 raccourcis inactifs');
});

// A media whose import failed on the server is neither still prepared by the
// server nor a file the overlay cannot read.
test('the status line counts a failed import apart', async () => {
  shell.body = () => {
    const body = soundboardBody();
    for (const entry of body.entries) {
      entry.item.failed = entry.itemId === 's-door' || entry.itemId === 's-boom';
    }
    return body;
  };
  await open();
  emit('overlay://soundboard-cache', { items: { 's-bruh': 'pending', 's-door': 'failed', 's-loose': 'failed' } });
  assert.equal(viewRoot.querySelector('.sb-cache').textContent, '1 son en préparation, 1 indisponible, 1 import échoué');
  // Each pad says which one it is, like the status line.
  const marks = () =>
    Object.fromEntries(
      pads().map((node) => [
        node.dataset.itemId,
        ['is-pending', 'is-failed', 'is-import-failed'].filter((name) => node.classList.contains(name)),
      ]),
    );
  assert.deepEqual(marks(), {
    's-boom': [],
    's-bruh': ['is-pending'],
    's-door': ['is-import-failed'],
    's-loose': ['is-failed'],
  });
  emit('overlay://soundboard-cache', { items: { 's-door': 'failed', 's-boom': 'failed' } });
  assert.equal(viewRoot.querySelector('.sb-cache').textContent, '2 imports échoués');
  assert.deepEqual(marks(), {
    's-boom': ['is-import-failed'],
    's-bruh': [],
    's-door': ['is-import-failed'],
    's-loose': [],
  });
});

// The soundboard stylesheet without its comments, and the body of the one rule
// that lists `selector`.
function soundboardCss() {
  return readFileSync(new URL('../../web/app/styles/soundboard.css', import.meta.url), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
}

function rule(selector) {
  const blocks = [...soundboardCss().matchAll(/([^{}]+)\{([^}]*)\}/g)];
  const found = blocks.filter(([, selectors]) => selectors.split(',').map((part) => part.trim()).includes(selector));
  assert.equal(found.length, 1, `one rule for ${selector}`);
  return found[0][2];
}

// The pad of a failed import says it in the words of the board's card; a
// file the overlay cannot read (or a media without file) is unavailable.
test('a pad tells a failed import from a file the overlay cannot play', () => {
  assert.match(rule('.sb-pad.is-import-failed .sb-pad-meta::after'), /content:\s*'Import échoué'/);
  assert.match(rule('.sb-pad.is-import-failed .sb-pad-meta::after'), /color:\s*var\(--red-text\)/);
  assert.match(rule('.sb-pad.is-failed .sb-pad-meta::after'), /content:\s*'Indisponible'/);
  assert.match(rule('.sb-pad.is-import-failed .sb-pad-meta'), /display:\s*flex/, 'the mark shows on a pad without duration');
  assert.match(rule('.sb-pad.is-import-failed .sb-pad-art'), /opacity:\s*0\.55/);
});

// Nothing of a sound is kept on this device: it is fetched while it plays.
// A `pending` sound is one the server still converts, so its pad, the status
// line and the refusal of a click say « en préparation », never a download to
// this device.
test('a pending sound is announced in preparation, never as a download', async () => {
  await open();
  emit('overlay://soundboard-cache', { items: { 's-bruh': 'pending' } });
  assert.ok(pad('s-bruh').classList.contains('is-pending'));
  const status = viewRoot.querySelector('.sb-cache').textContent;
  assert.equal(status, '1 son en préparation');
  assert.doesNotMatch(status, /télécharg|appareil/i);

  assert.match(rule('.sb-pad.is-pending .sb-pad-meta::after'), /content:\s*'En préparation…'/);
  // No mark the stylesheet draws on a pad speaks of a download or of « ici ».
  const marks = [...soundboardCss().matchAll(/content:\s*'([^']*)'/g)].map(([, text]) => text);
  assert.ok(marks.includes('En préparation…'), marks.join(' | '));
  for (const text of marks) {
    assert.doesNotMatch(text, /télécharg|\bici\b/i, text);
  }

  shell.answers.set('soundboard_play', 'not_cached');
  pad('s-bruh').querySelector('.sb-pad-play').click();
  await settle();
  const refusals = toastMessages().filter((message) => /n’est prêt|préparation/.test(message));
  assert.ok(refusals.some((message) => /^Ce son est encore en préparation sur le serveur : réessaie/.test(message)), toastMessages().join(' | '));
  for (const message of refusals) {
    assert.doesNotMatch(message, /télécharg|sur cet appareil/i, message);
  }
});

// --- Sections and pads ------------------------------------------------------------------

test('sections show their name, their count and how to fill them', async () => {
  shell.body = richBody;
  await open();
  const head = (id) => section(id).querySelector('.sb-section-head');
  assert.equal(head('c-m').querySelector('.sb-section-count').textContent, '2');
  assert.equal(head('').querySelector('.sb-section-title').textContent, 'Sans catégorie');
  assert.equal(head('c-x').querySelector('.sb-section-count').textContent, '0');
  assert.equal(section('c-x').querySelector('.sb-section-empty').textContent, 'Glisse un son ici.');
  assert.equal(head('c-x').querySelector('.sb-random'), null, 'nothing to draw at random');
  assert.equal(head('c-m').querySelector('.sb-random').getAttribute('title'), 'Jouer un son au hasard de « Mèmes »');
  assert.equal(head('').querySelector('.sb-random').getAttribute('title'), 'Jouer un son au hasard de « Sans catégorie »');
  assert.equal(head('c-m').querySelector('.sb-section-more').getAttribute('aria-label'), 'Gérer la catégorie Mèmes');
  assert.equal(head('').querySelector('.sb-section-more'), null, 'the unsorted sounds are not a category');
  assert.equal(head('c-m').getAttribute('draggable'), 'true');
  assert.equal(head('').getAttribute('draggable'), null);
  const randomKey = head('c-m').querySelector('.sb-section-key');
  assert.equal(randomKey.textContent, 'Ctrl + Alt + M');
  assert.equal(randomKey.getAttribute('title'), 'Raccourci du son aléatoire de cette catégorie');
  assert.equal(head('c-b').querySelector('.sb-section-key'), null);

  emit('overlay://shortcut-conflicts', [LOST_RANDOM]);
  await settle();
  const lost = section('c-m').querySelector('.sb-section-head').querySelector('.sb-section-key');
  assert.ok(lost.classList.contains('is-lost'));
  assert.notEqual(lost.getAttribute('title'), 'Raccourci du son aléatoire de cette catégorie');
  assert.equal(lost.firstElementChild.firstElementChild.getAttribute('d'), iconPath('warning'));

  // Sorted, a category cannot take a dropped sound.
  const sort = viewRoot.querySelector('.sb-sort');
  sort.value = 'title';
  sort.dispatch('change');
  assert.equal(section('c-x').querySelector('.sb-section-empty').textContent, 'Aucun son dans cette catégorie.');
  assert.equal(section('c-m').querySelector('.sb-section-head').getAttribute('draggable'), null);

  await open({ guestMode: true });
  assert.equal(viewRoot.querySelector('.sb-section-more'), null, 'a read-only session manages no category');
});

test('pads show the name, duration, volume, favorite, shortcut and picture of a sound', async () => {
  shell.body = richBody;
  await open();
  const boom = pad('s-boom');
  const play = boom.querySelector('.sb-pad-play');
  assert.equal(play.getAttribute('aria-label'), 'Jouer Vine boom');
  assert.equal(play.getAttribute('title'), 'Vine boom');
  assert.equal(boom.querySelector('.sb-pad-title').textContent, 'Vine boom');
  assert.match(boom.querySelector('.sb-pad-meta').textContent, /^0:0380\s%$/u);
  assert.match(boom.querySelector('.sb-pad-volume').textContent, /^80\s%$/u);
  assert.equal(pad('s-door').querySelector('.sb-pad-volume'), null, 'the default volume is not shown');
  assert.equal(boom.querySelector('.sb-pad-fav').getAttribute('title'), 'Favori du board');
  assert.equal(pad('s-door').querySelector('.sb-pad-fav'), null);
  const keyNode = boom.querySelector('.sb-pad-key');
  assert.equal(keyNode.textContent, 'Ctrl + 1');
  assert.equal(keyNode.getAttribute('title'), 'Raccourci global');
  assert.equal(pad('s-door').querySelector('.sb-pad-key'), null);
  assert.equal(boom.querySelector('.sb-pad-more').getAttribute('aria-label'), 'Réglages de Vine boom');
  assert.equal(boom.querySelector('.sb-pad-progress').getAttribute('aria-hidden'), 'true');

  // A picture, else the glyph of the media kind.
  const picture = pad('s-bruh').querySelector('.sb-pad-art');
  assert.ok(picture.classList.contains('has-art'));
  const img = picture.querySelector('img');
  assert.equal(img.getAttribute('src'), 'https://cdn.example/bruh.jpg');
  assert.equal(img.getAttribute('alt'), '');
  assert.equal(img.getAttribute('loading'), 'lazy');
  assert.equal(img.getAttribute('draggable'), 'false');
  assert.ok(!boom.querySelector('.sb-pad-art').classList.contains('has-art'));
  assert.equal(boom.querySelector('.sb-pad-art').firstElementChild.firstElementChild.getAttribute('d'), iconPath('audio'));
  assert.equal(pad('s-loose').querySelector('.sb-pad-art').firstElementChild.firstElementChild.getAttribute('d'), iconPath('video'));

  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  const lostKey = pad('s-boom').querySelector('.sb-pad-key');
  assert.ok(lostKey.classList.contains('is-lost'));
  assert.notEqual(lostKey.getAttribute('title'), 'Raccourci global');
  assert.equal(lostKey.firstElementChild.firstElementChild.getAttribute('d'), iconPath('warning'));
  assert.match(pad('s-boom').querySelector('.sb-pad-play').getAttribute('title'), /^Vine boom : ./);

  // The settings button opens the sound's window; the tab itself stays as it was.
  const tab = viewRoot.querySelector('.soundboard');
  await harness.openDetail('s-boom');
  assert.equal(detailPart('.hp-page-title').textContent, 'Vine boom');
  assert.equal(viewRoot.querySelector('.soundboard'), tab, 'the tab is not repainted');
  assert.equal(tab.className, 'soundboard');
});

test('a sound of another guild’s cache state or playback leaves the pads alone', async () => {
  await open();
  emit('overlay://soundboard-cache', { items: { other: 'failed' } });
  emit('overlay://soundboard-playback', { playing: [{ itemId: 'other', positionMs: 0, durationMs: 1000, paused: false }], mode: 'cut' });
  for (const node of pads()) {
    assert.ok(!node.classList.contains('is-failed'));
    assert.ok(!node.classList.contains('is-playing'));
  }
  assert.equal(viewRoot.querySelector('.sb-cache').textContent, '');
});

test('the tab reads the engine state again when another guild opens it', async () => {
  await open();
  const reads = () => shell.commands.filter((entry) => entry.name === 'soundboard_playback_get').length;
  const before = reads();
  mount();
  await settle();
  assert.equal(reads(), before, 'a repaint of the same guild does not ask again');
  state.guilds = [
    {
      membership: { guildId: '222', guildName: 'GG', role: 'member', guestMode: false, muted: false },
      connection: { status: 'connected', sessionMode: 'normal' },
    },
  ];
  state.activeGuildId = '222';
  mount();
  await settle();
  assert.equal(reads(), before + 1);
});

// --- Structure of every state -----------------------------------------------------

// The nodes this view draws: the tab and its dialogs (the menus are drawn by
// core/contextmenu.js from the entries the view gives).
const ownNodes = () => [viewRoot, dialogRoot()].flatMap((root) => nodesOf(root).slice(1));

test('every button is a plain button or the submit of its form, and is styled', async () => {
  const wrong = new Set();
  await walkStates((name) => {
    for (const node of ownNodes()) {
      if (node.tagName !== 'BUTTON') {
        continue;
      }
      // A dialog moves its actions out of the form: a submit names its form.
      const type = node.getAttribute('type');
      const form = node.closest('form') || dialogRoot().querySelector(`#${node.getAttribute('form')}`);
      if (!(type === 'button' || (type === 'submit' && form && form.tagName === 'FORM'))) {
        wrong.add(`${name}: type "${type}" on « ${node.textContent} »`);
      }
      if (classesOf(node).length === 0) {
        wrong.add(`${name}: unstyled button « ${node.textContent} »`);
      }
    }
  });
  assert.deepEqual([...wrong], []);
});

test('every field says what it holds and is styled as a field', async () => {
  const wrong = new Set();
  await walkStates((name) => {
    for (const node of ownNodes()) {
      if (node.tagName === 'INPUT') {
        const type = node.getAttribute('type');
        if (!type) {
          wrong.add(`${name}: input without type (${classesOf(node).join('.')})`);
        } else if (['text', 'search'].includes(type) && !classesOf(node).includes('field')) {
          wrong.add(`${name}: ${type} input not styled as a field`);
        }
      } else if (node.tagName === 'SELECT' && !classesOf(node).includes('field')) {
        wrong.add(`${name}: select not styled as a field`);
      }
    }
  });
  assert.deepEqual([...wrong], []);
});

test('every box and every drawn mark is styled', async () => {
  // A box without a class lays nothing out, and an empty span (a dot, a bar,
  // a spacer, a placeholder) without a class draws nothing at all.
  const BOXES = ['DIV', 'SECTION', 'HEADER', 'ASIDE', 'UL', 'FORM', 'LABEL'];
  const bare = new Set();
  await walkStates((name) => {
    for (const node of ownNodes()) {
      const mark = node.tagName === 'SPAN' && node.textContent === '';
      if ((BOXES.includes(node.tagName) || mark) && classesOf(node).length === 0) {
        bare.add(`${name}: bare ${node.tagName.toLowerCase()} in ${classesOf(node.parentElement).join('.')}`);
      }
    }
  });
  assert.deepEqual([...bare], []);
});

test('every menu entry has its icon, and the destructive one of a category stands apart', async () => {
  shell.body = richBody;
  await open();
  const check = (label) => {
    const menu = document.body.querySelector('.ctx-menu');
    const children = [...menu.children];
    const items = children.filter((node) => classesOf(node).includes('ctx-item'));
    for (const item of items) {
      assert.equal(item.firstElementChild.tagName, 'SVG', `${label}: « ${item.textContent} » has an icon`);
    }
    const danger = items.filter((node) => classesOf(node).includes('is-danger'));
    if (label === 'sound menu') {
      // A sound is never removed: its last entry only puts it back in the default section.
      assert.equal(danger.length, 0, `${label}: nothing destructive`);
      assert.equal(items.at(-1).textContent, 'Remettre dans « Sans catégorie »');
    } else {
      assert.equal(danger.length, 1, `${label}: one destructive entry`);
      assert.equal(children[children.indexOf(danger[0]) - 1].getAttribute('role'), 'separator', `${label}: a separator before it`);
    }
    closeContextMenu();
  };
  pad('s-bruh').dispatch('contextmenu', { clientX: 10, clientY: 10 });
  check('sound menu');
  // « Mèmes » has a random shortcut, « Bruitages » sits between two others.
  for (const categoryId of ['c-m', 'c-b']) {
    section(categoryId).querySelector('.sb-section-more').dispatch('click', { clientX: 10, clientY: 10 });
    check(`category ${categoryId} menu`);
  }
});

test('the fields of the toolbar say what they look for', async () => {
  await open();
  const search = viewRoot.querySelector('.sb-search');
  assert.equal(search.placeholder, 'Rechercher');
  assert.equal(search.getAttribute('aria-label'), 'Rechercher un son');
  const sort = viewRoot.querySelector('.sb-sort');
  assert.equal(sort.getAttribute('aria-label'), 'Trier les sons');
  assert.deepEqual(
    sort.querySelectorAll('option').map((node) => [node.value, node.textContent]),
    [
      ['custom', 'Mon ordre'],
      ['title', 'Titre'],
      ['duration', 'Durée'],
    ],
  );
  sort.value = 'title';
  sort.dispatch('change');
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-bruh', 's-boom', 's-door', 's-loose'], 'sorted by title in each section');

});

test('the active favorites filter survives a repaint', async () => {
  await open();
  viewRoot.querySelector('.sb-favorites').click();
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settleMany();
  const chip = viewRoot.querySelector('.sb-favorites');
  assert.ok(chip.classList.contains('is-active'));
  assert.equal(chip.getAttribute('aria-pressed'), 'true');
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-boom']);
});

test('the read-only banner shows on a read-only session only, as a status', async () => {
  await open();
  assert.equal(viewRoot.querySelector('.sb-readonly'), null);
  await open({ sessionMode: 'invite_read_only' });
  const banner = viewRoot.querySelector('.sb-readonly');
  assert.equal(banner.getAttribute('role'), 'status');
  assert.match(banner.textContent, /lecture seule/);
});

test('categories without sounds, or sounds without categories, are no empty soundboard', async () => {
  shell.body = () => ({ ...soundboardBody(), entries: [] });
  await open();
  assert.equal(viewRoot.querySelector('.sb-empty'), null);
  assert.deepEqual(viewRoot.querySelectorAll('.sb-section-title').map((node) => node.textContent), ['Mèmes', 'Bruitages']);

  shell.body = () => ({ ...soundboardBody(), categories: [] });
  await open();
  assert.equal(viewRoot.querySelector('.sb-empty'), null);
  assert.equal(pads().length, 4);
});

test('a sound that just started reads 0:00', async () => {
  await open();
  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 0, durationMs: 3000, paused: false }], mode: 'cut' });
  assert.equal(viewRoot.querySelector('.sb-now-time').textContent, '0:00 / 0:03');
  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 400, durationMs: null, paused: false }], mode: 'cut' });
  assert.equal(viewRoot.querySelector('.sb-now-time').textContent, '0:00 / 0:00');
});

test('without an active guild the tab reads nothing and shows no failure', async () => {
  state.activeGuildId = null;
  view.resetSoundboardForTests();
  const tree = view.renderSoundboard();
  await settleMany();
  assert.equal(shell.calls.length, 0);
  assert.ok(tree.querySelector('.sb-skeleton'), 'it waits for a guild');
  assert.ok(!tree.textContent.includes('indisponible'));
});

test('the role of the live session wins over the stored membership', async () => {
  setGuild();
  state.info = { member: { role: 'guest' } };
  view.resetSoundboardForTests();
  mount();
  await settleMany();
  assert.ok(viewRoot.querySelector('.sb-unavailable'), 'a member turned guest is a guest');
  assert.equal(shell.calls.length, 0);

  setGuild({ role: 'guest' });
  state.info = { member: { role: 'member' } };
  view.resetSoundboardForTests();
  mount();
  await settleMany();
  assert.equal(pads().length, 4, 'a guest turned member reads the soundboard');
});
