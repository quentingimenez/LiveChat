// Soundboard tab — editing: the window of a sound, the shortcut capture, the
// menus of a sound and of a category, and the dialogs (lost shortcuts,
// category name).
//
// What this file protects, over views/soundboard.js and a recorder in place
// of the shell (helpers/soundboard-harness.mjs):
//  - the sound's window (the board's detail window) names the sound and what it is, plays it, shows the volume
//    while it moves and saves it when released (a double click puts the
//    default back), moves it to another category or one step up or down,
//    toggles the board favorite, and puts it back in the default section (a
//    refusal keeps it where it was); a sound is never removed;
//  - Escape closes the window, but not over a menu, a dialog or another tab;
//  - the shortcut field: define, change, clear, lost (with its reason), and
//    read-only; the capture ignores lone modifiers, refuses bare and
//    unsupported keys, stops when the tab is left, and remembers the
//    character the member typed for this computer;
//  - the lost shortcuts dialog names each shortcut and opens its sound;
//  - a category is created, renamed, given or cleared a random shortcut,
//    moved and deleted from its menu; a sound's menu plays, opens, favorites
//    it and puts it back in the default section; a read-only session only plays and opens.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness, httpError, soundboardBody } from './helpers/soundboard-harness.mjs';

const harness = await createSoundboardHarness();
after(() => harness.done());
const { shell, emit, state, viewRoot, open, settle, settleMany, dialogRoot, pad, section, detailPart, writes, toastMessages, menuItems } = harness;
const { closeContextMenu } = await import('../../web/app/core/contextmenu.js');
const { icon } = await import('../../web/app/core/dom.js');
const { TYPING_KEY_WARNING, UNSUPPORTED_KEY_MESSAGE } = await import('../../web/app/core/accelerators.js');
const { lostReason, VOLUME_MAX, VOLUME_MIN } = await import('../../web/app/views/soundboard-model.js');
// The window loads every view before painting: the board registers the
// shared icons the soundboard draws too.
await import('../../web/app/views/board.js');

beforeEach(async () => {
  await harness.reset();
  closeContextMenu();
});

// --- Helpers -----------------------------------------------------------------

const iconPath = (name) => icon(name).firstElementChild.getAttribute('d');
const iconsIn = (node) => node.querySelectorAll('svg').map((svg) => svg.firstElementChild.getAttribute('d'));
const dialog = () => dialogRoot().querySelector('.dialog');
const labels = () => menuItems().map((entry) => entry.label);
const choose = (label) => {
  const entry = menuItems().find((value) => value.label === label);
  assert.ok(entry, `menu entry ${label}: ${labels().join(' | ')}`);
  entry.node.click();
};

function key(keyName, keyCode, modifiers = {}) {
  return window.dispatch('keydown', { key: keyName, keyCode, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, ...modifiers });
}

async function openDetail(itemId, options) {
  await open(options);
  await harness.openDetail(itemId);
  return harness.detailWindow();
}

// The window is modal: another sound's settings open once it is closed.
async function switchTo(itemId) {
  detailPart('.hp-back').click();
  await harness.closed();
  await harness.openDetail(itemId);
}

function held() {
  let release;
  const promise = new Promise((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

const LOST_SOUND = { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' };
const LOST_RANDOM = { accelerator: 'Ctrl+Alt+M', source: 'soundboard_category', categoryId: 'c-m', reason: 'conflict', winner: 'shortcut' };

// --- Sound window --------------------------------------------------------------

test('the window names the sound, says what it is, shows its picture and plays it', async () => {
  shell.body = () => {
    const body = soundboardBody();
    body.entries[1].item.artwork = { url: 'https://cdn.example/bruh.jpg', width: 400, height: 400 };
    return body;
  };
  const window = await openDetail('s-boom');
  assert.equal(window.getAttribute('aria-label'), 'Détails de Vine boom');
  assert.equal(window.getAttribute('role'), 'dialog');
  assert.equal(detailPart('.hp-page-title').textContent, 'Vine boom');
  assert.equal(detailPart('.hp-page-kicker').textContent, 'Audio · 0:03');
  assert.equal(detailPart('.hp-page-audio').querySelector('img'), null, 'no picture, no image');
  assert.ok(detailPart('.hp-page-audio-glyph'), 'a glyph stands for the picture');
  detailPart('.hp-page-send').click();
  await settle();
  assert.deepEqual(shell.commands.at(-1), { name: 'soundboard_play', payload: { itemId: 's-boom' } });

  await switchTo('s-loose');
  assert.equal(detailPart('.hp-page-kicker').textContent, 'Son d’une vidéo · 0:02');

  await switchTo('s-bruh');
  const picture = detailPart('.hp-page-audio').querySelector('img');
  assert.equal(picture.src, 'https://cdn.example/bruh.jpg');
  assert.equal(picture.alt, '');

  const back = detailPart('.hp-back');
  back.click();
  assert.equal(await harness.closed(), true);
  assert.equal(harness.detailWindow(), null);
  assert.ok(pad('s-bruh'), 'the sounds are still there');
});

test('the window is the board’s, without its hover preview', async () => {
  const window = await openDetail('s-boom');
  assert.ok(window.classList.contains('hp-page'));
  assert.ok(detailPart('.hp-page-stage'), 'the stage of the board window');
  assert.ok(detailPart('.hp-page-info'), 'its information column');
  assert.ok(detailPart('.hp-page-footer'), 'pinned footer');
  assert.ok(detailPart('.hp-page-tools'), 'the top bar tools');
  assert.equal(document.body.querySelector('.hp-overlay'), null, 'no hover preview');
  // Hovering a pad never opens one.
  pad('s-bruh').dispatch('mouseenter');
  await settle();
  assert.equal(document.body.querySelector('.hp-overlay'), null);
});

test('the volume shows while it moves, is saved when released, and a double click puts the default back', async () => {
  await openDetail('s-boom');
  const volume = detailPart('.sb-volume');
  assert.equal(volume.getAttribute('type'), 'range');
  assert.equal(volume.getAttribute('min'), String(VOLUME_MIN));
  assert.equal(volume.getAttribute('max'), String(VOLUME_MAX));
  assert.equal(volume.getAttribute('step'), '5');
  assert.equal(volume.getAttribute('aria-label'), 'Volume de Vine boom');
  assert.match(detailPart('.sb-volume-value').textContent, /^80\s%$/u);
  volume.value = '125';
  volume.dispatch('input');
  assert.match(detailPart('.sb-volume-value').textContent, /^125\s%$/u);
  assert.equal(writes().length, 0, 'moving the slider writes nothing');
  volume.dispatch('change');
  await settle();
  assert.equal(writes()[0].body.volume, 125);

  const again = detailPart('.sb-volume');
  again.dispatch('dblclick');
  await settle();
  assert.equal(writes().at(-1).body.volume, 100);
  assert.match(detailPart('.sb-volume-value').textContent, /^100\s%$/u);
});

test('a setting changed from the keyboard keeps the focus through the repaint', async () => {
  // Four sounds in « Mèmes »: the second can go down then up without
  // reaching an edge, where its button would turn off.
  shell.body = () => {
    const body = soundboardBody();
    for (const entry of body.entries) {
      entry.categoryId = 'c-m';
    }
    return body;
  };
  await openDetail('s-bruh');
  const button = (label) => () => detailPart('.sb-move').querySelectorAll('.btn').find((node) => node.textContent.includes(label));
  const control = (selector) => () => detailPart(selector);
  const steps = [
    ['Descendre', button('Descendre'), (node) => node.dispatch('click')],
    ['Monter', button('Monter'), (node) => node.dispatch('click')],
    ['volume', control('.sb-volume'), (node) => { node.value = '60'; node.dispatch('change'); }],
    ['favori', control('.hp-fav'), (node) => node.dispatch('click')],
    ['catégorie', control('.sb-category'), (node) => { node.value = 'c-b'; node.dispatch('change'); }],
  ];
  for (const [name, find, change] of steps) {
    const before = writes().length;
    const node = find();
    assert.ok(!node.disabled, `${name} can be used`);
    node.focus();
    change(node);
    await settleMany();
    assert.ok(writes().length > before, `${name} saved something`);
    const repainted = find();
    assert.notEqual(repainted, node, `${name}: the window was rebuilt`);
    assert.equal(document.activeElement, repainted, `${name} keeps the focus`);
  }
});

test('a read-only window shows the settings without letting them change', async () => {
  await openDetail('s-boom', { guestMode: true });
  const volume = detailPart('.sb-volume');
  assert.equal(volume.disabled, true);
  assert.equal(volume.title, '', 'no reset hint on a slider that cannot move');
  volume.dispatch('dblclick');
  await settle();
  assert.equal(writes().length, 0);
  assert.equal(detailPart('.sb-category').disabled, true);
  assert.equal(detailPart('.hp-fav'), null);
  assert.equal(detailPart('.sb-move'), null);
  assert.equal(detailPart('.sb-shortcut').disabled, true);
  assert.equal(detailPart('.sb-shortcut').getAttribute('title'), null);
  assert.equal(detailPart('.sb-shortcut-clear'), null);
  assert.match(detailPart('.hint').textContent, /lecture seule/);
});

test('the category list offers every category and moves the sound', async () => {
  await openDetail('s-boom');
  const select = detailPart('.sb-category');
  assert.equal(select.getAttribute('aria-label'), 'Catégorie');
  const options = select.querySelectorAll('option');
  assert.deepEqual(
    options.map((node) => [node.value, node.textContent, Boolean(node.selected)]),
    [
      ['', 'Sans catégorie', false],
      ['c-m', 'Mèmes', true],
      ['c-b', 'Bruitages', false],
    ],
  );
  assert.equal(select.value, 'c-m');
  select.value = '';
  select.dispatch('change');
  await settleMany();
  assert.deepEqual(writes()[0].body, { categoryId: null, volume: 80, accelerator: 'Ctrl+1' });
  assert.equal(section('').querySelectorAll('.sb-pad').at(-1).dataset.itemId, 's-boom');
  assert.equal(detailPart('.sb-category').value, '');
  assert.ok(detailPart('.sb-category').querySelectorAll('option')[0].selected);
});

test('the place buttons move the sound one step', async () => {
  await openDetail('s-boom');
  const [up, down] = detailPart('.sb-move').querySelectorAll('button');
  assert.equal(up.textContent, 'Monter');
  assert.equal(down.textContent, 'Descendre');
  assert.equal(up.disabled, true, 'the first sound cannot go up');
  assert.equal(down.disabled, false);
  down.click();
  await settleMany();
  assert.deepEqual(writes().at(-1).body.entries, ['s-bruh', 's-boom', 's-door', 's-loose']);
  const [upAgain] = detailPart('.sb-move').querySelectorAll('button');
  upAgain.click();
  await settleMany();
  assert.deepEqual(writes().at(-1).body.entries, ['s-boom', 's-bruh', 's-door', 's-loose']);

  await switchTo('s-loose');
  const [, last] = detailPart('.sb-move').querySelectorAll('button');
  assert.equal(last.disabled, true, 'the last sound cannot go down');
});

test('the favorite button toggles the board favorite', async () => {
  await openDetail('s-boom');
  const favorite = detailPart('.hp-fav');
  assert.equal(favorite.textContent, 'Retirer des favoris');
  assert.equal(favorite.getAttribute('aria-pressed'), 'true');
  assert.ok(detailPart('.hp-page-tools').contains(favorite), 'the star lives in the top bar');
  assert.ok(favorite.classList.contains('is-on'));
  favorite.click();
  await settle();
  assert.deepEqual(writes().at(-1), { method: 'PUT', path: '/overlay/media-board/items/s-boom/favorite', body: { favorite: false } });
  const off = detailPart('.hp-fav');
  assert.equal(off.textContent, 'Ajouter aux favoris');
  assert.equal(off.getAttribute('aria-pressed'), 'false');
  assert.ok(!off.classList.contains('is-on'));
  assert.equal(pad('s-boom').querySelector('.sb-pad-fav'), null);
});

test('a refused reset keeps the sound in its category, an accepted one says so', async () => {
  await openDetail('s-boom');
  shell.routes.set('PUT /overlay/soundboard/entries/s-boom', httpError(500, 'internal'));
  const reset = detailPart('.sb-reset');
  assert.equal(reset.textContent, 'Remettre dans « Sans catégorie »');
  reset.click();
  await settleMany();
  assert.ok(harness.detailWindow(), 'the window stays');
  assert.ok(section('c-m').querySelector('.sb-pad[data-item-id="s-boom"]'), 'the sound is back in its category');
  assert.equal(toastMessages().length, 1);
  shell.routes.clear();
  detailPart('.sb-reset').click();
  await settleMany();
  assert.ok(harness.detailWindow(), 'the window stays on the sound');
  assert.equal(section('').querySelectorAll('.sb-pad').at(-1).dataset.itemId, 's-boom');
  assert.equal(detailPart('.sb-reset'), null, 'a sound with no category has nothing to put back');
  assert.ok(toastMessages().includes('« Vine boom » remis dans « Sans catégorie ».'));
});

test('a sound has no way out of the soundboard', async () => {
  await openDetail('s-boom');
  assert.equal(detailPart('.sb-remove'), null);
  assert.equal(viewRoot.querySelector('.sb-add'), null);
  pad('s-boom').dispatch('contextmenu', { clientX: 5, clientY: 5 });
  assert.ok(!labels().some((label) => /Retirer de la soundboard|Ajouter à ma soundboard/.test(label)), labels().join(' | '));
});

test('Escape closes the window, but not over a menu, a dialog or another tab', async () => {
  await openDetail('s-boom');
  pad('s-bruh').dispatch('contextmenu', { clientX: 5, clientY: 5 });
  key('Escape', 27);
  assert.ok(harness.detailWindow(), 'a menu is open');
  closeContextMenu();

  const blocker = document.createElement('div');
  dialogRoot().append(blocker);
  key('Escape', 27);
  assert.ok(harness.detailWindow(), 'a dialog is open');
  dialogRoot().replaceChildren();

  state.tab = 'board';
  key('Escape', 27);
  assert.ok(harness.detailWindow(), 'the tab is not shown');
  state.tab = 'soundboard';
  key('Enter', 13);
  assert.ok(harness.detailWindow(), 'another key does nothing');
  key('Escape', 27);
  assert.equal(await harness.closed(), true);
  assert.equal(harness.detailWindow(), null);
});

// --- Shortcut field and capture ------------------------------------------------------

test('the shortcut field defines, changes, clears and explains a lost shortcut', async () => {
  await openDetail('s-bruh');
  const empty = detailPart('.sb-shortcut');
  assert.ok(empty.classList.contains('is-empty'));
  assert.equal(empty.textContent, 'Définir');
  assert.deepEqual(iconsIn(empty), [iconPath('plus')]);
  assert.equal(detailPart('.sb-shortcut-clear'), null);

  await switchTo('s-boom');
  const set = detailPart('.sb-shortcut');
  assert.ok(!set.classList.contains('is-empty'));
  assert.equal(set.querySelector('kbd').textContent, 'Ctrl + 1');
  assert.equal(set.getAttribute('title'), 'Changer le raccourci');
  assert.deepEqual(iconsIn(set), [iconPath('edit')]);
  assert.equal(detailPart('.sb-lost-reason'), null);

  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  const lost = detailPart('.sb-shortcut');
  assert.ok(lost.classList.contains('is-lost'));
  assert.equal(lost.getAttribute('title'), lostReason(LOST_SOUND));
  assert.deepEqual(iconsIn(lost), [iconPath('warning'), iconPath('edit')]);
  assert.equal(detailPart('.sb-lost-reason').textContent, lostReason(LOST_SOUND));

  const clear = detailPart('.sb-shortcut-clear');
  assert.equal(clear.getAttribute('aria-label'), 'Retirer le raccourci');
  clear.click();
  await settleMany();
  assert.equal(shell.commands.filter((entry) => entry.name === 'soundboard_check_accelerator').length, 0, 'clearing needs no check');
  assert.deepEqual(writes().at(-1).body, { categoryId: 'c-m', volume: 80, accelerator: null });
  assert.ok(detailPart('.sb-shortcut').classList.contains('is-empty'));
});

test('the capture waits for a real key and stops when the tab is left', async () => {
  await openDetail('s-bruh');
  detailPart('.sb-shortcut').click();
  await settle();
  const recording = detailPart('.sb-shortcut');
  assert.ok(recording.classList.contains('is-capturing'));
  assert.equal(recording.getAttribute('title'), 'Annuler');
  assert.match(recording.textContent, /^Appuie sur une touche…/);
  assert.equal(recording.querySelector('kbd').textContent, 'Échap');

  // A lone modifier keeps recording.
  assert.equal(key('Control', 17, { ctrlKey: true }), false, 'the key does not reach the page');
  assert.ok(detailPart('.sb-shortcut.is-capturing'));
  // A key Windows cannot register is refused, recording goes on.
  key('Dead', 0, { ctrlKey: true });
  assert.ok(toastMessages().includes(UNSUPPORTED_KEY_MESSAGE));
  assert.ok(detailPart('.sb-shortcut.is-capturing'));
  assert.equal(writes().length, 0);

  // A click on the recording field cancels.
  detailPart('.sb-shortcut').click();
  await settle();
  assert.equal(detailPart('.sb-shortcut.is-capturing'), null);

  // Leaving the tab drops the capture: the key goes on to the page.
  detailPart('.sb-shortcut').click();
  await settle();
  state.tab = 'board';
  assert.equal(key('2', 50, { ctrlKey: true }), true, 'the key reaches the page');
  state.tab = 'soundboard';
  key('3', 51, { ctrlKey: true });
  await settleMany();
  assert.equal(writes().length, 0, 'nothing was recorded');
  assert.equal(shell.commands.filter((entry) => entry.name === 'soundboard_check_accelerator').length, 0);
});

test('a key pressed alone is recorded, and a typing key says it is captured everywhere', async () => {
  shell.answers.set('soundboard_check_accelerator', { ok: true });
  await openDetail('s-bruh');

  // A key that types nothing is saved without a word.
  detailPart('.sb-shortcut').click();
  await settle();
  assert.equal(key('F13', 124), false, 'the key does not reach the page');
  await settleMany();
  assert.equal(writes().at(-1).body.accelerator, 'F13');
  assert.equal(detailPart('.sb-shortcut').querySelector('kbd').textContent, 'F13');
  assert.deepEqual(harness.toasts(), []);
  assert.equal(shell.commands.filter((entry) => entry.name === 'soundboard_check_accelerator').at(-1).payload.accelerator, 'F13');

  // A letter alone is saved too, with a warning that is not an error.
  detailPart('.sb-shortcut').click();
  await settle();
  key('x', 88);
  await settleMany();
  assert.equal(writes().at(-1).body.accelerator, 'X');
  assert.deepEqual(harness.toasts(), [{ message: TYPING_KEY_WARNING, error: false }]);
});

test('Escape pressed alone cancels the capture, with a modifier it is recorded', async () => {
  shell.answers.set('soundboard_check_accelerator', { ok: true });
  await openDetail('s-bruh');
  detailPart('.sb-shortcut').click();
  await settle();
  key('Escape', 27);
  await settleMany();
  assert.equal(detailPart('.sb-shortcut.is-capturing'), null);
  assert.equal(writes().length, 0);
  assert.deepEqual(harness.toasts(), []);

  detailPart('.sb-shortcut').click();
  await settle();
  key('Escape', 27, { shiftKey: true });
  await settleMany();
  assert.equal(writes().at(-1).body.accelerator, 'Shift+Escape');
});

test('the character typed for a shortcut is remembered on this computer', async () => {
  const stored = new Map();
  const realStorage = globalThis.localStorage;
  globalThis.localStorage = {
    getItem: (name) => (stored.has(name) ? stored.get(name) : null),
    setItem: (name, value) => stored.set(name, String(value)),
    removeItem: (name) => stored.delete(name),
  };
  try {
    shell.answers.set('soundboard_check_accelerator', { ok: true });
    shell.routes.set('PUT /overlay/soundboard/entries/s-bruh', (body) => ({ ok: true, status: 200, body: { entry: { ...soundboardBody().entries[1], ...body } } }));
    await openDetail('s-bruh');
    detailPart('.sb-shortcut').click();
    await settle();
    key('ä', 65, { ctrlKey: true });
    await settleMany();
    assert.equal(writes().at(-1).body.accelerator, 'CommandOrControl+A');
    assert.equal(detailPart('.sb-shortcut').querySelector('kbd').textContent, 'Ctrl + ä');
    // The same key typed as its plain letter forgets the remembered one.
    detailPart('.sb-shortcut').click();
    await settle();
    key('a', 65, { ctrlKey: true });
    await settleMany();
    assert.equal(detailPart('.sb-shortcut').querySelector('kbd').textContent, 'Ctrl + A');
  } finally {
    globalThis.localStorage = realStorage;
  }
});

// --- Lost shortcuts dialog --------------------------------------------------------------

test('the lost shortcuts dialog names each shortcut, says why and opens its sound', async () => {
  await open();
  const unknown = { accelerator: 'F8', source: 'soundboard_sound', itemId: 'gone', reason: 'conflict' };
  emit('overlay://shortcut-conflicts', [LOST_SOUND, LOST_RANDOM, unknown]);
  await settle();
  viewRoot.querySelector('.sb-lost').click();
  await settle();
  assert.equal(dialog().querySelector('h2').textContent, '3 raccourcis inactifs');
  assert.match(dialog().querySelector('.hint').textContent, /cet ordinateur/);
  const rows = dialog().querySelector('.sb-lost-list').querySelectorAll('li');
  assert.deepEqual(
    rows.map((row) => [row.querySelector('kbd').textContent, row.querySelector('.sb-lost-name').textContent, row.querySelector('.sb-lost-why').textContent]),
    [
      ['Ctrl + 1', 'Vine boom', lostReason(LOST_SOUND)],
      ['Ctrl + Alt + M', 'Aléatoire : Mèmes', lostReason(LOST_RANDOM)],
      ['F8', 'Raccourci inconnu', lostReason(unknown)],
    ],
  );
  assert.deepEqual(rows.map((row) => row.querySelectorAll('button').length), [1, 0, 0], 'only a sound of the soundboard can be changed');
  const edit = rows[0].querySelector('button');
  assert.equal(edit.textContent, 'Modifier');
  edit.click();
  await settle();
  assert.equal(dialogRoot().children.length, 0, 'the dialog closes');
  assert.equal(detailPart('.hp-page-title').textContent, 'Vine boom');

  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  viewRoot.querySelector('.sb-lost').click();
  await settle();
  assert.equal(dialog().querySelector('h2').textContent, 'Un raccourci inactif');
  const close = dialog().querySelector('.actions').querySelector('button');
  assert.equal(close.textContent, 'Fermer');
  close.click();
  assert.equal(dialogRoot().children.length, 0);

  await open({ guestMode: true });
  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  viewRoot.querySelector('.sb-lost').click();
  await settle();
  assert.equal(dialog().querySelector('.sb-lost-list').querySelector('button'), null, 'read-only: nothing to change');
});

// --- Categories ----------------------------------------------------------------------

test('a new category is named in a dialog that stays open on a refusal', async () => {
  await open();
  const create = viewRoot.querySelector('.sb-new-category');
  assert.equal(create.textContent, 'Catégorie');
  create.click();
  await settle();
  assert.equal(dialog().querySelector('h2').textContent, 'Nouvelle catégorie');
  const input = dialog().querySelector('input');
  assert.equal(input.getAttribute('aria-label'), 'Nom de la catégorie');
  assert.equal(input.getAttribute('maxlength'), '64');
  assert.equal(input.value, '');
  assert.equal(dialog().querySelector('.sb-field-label').textContent, 'Nom');
  const [cancel, submit] = dialog().querySelector('.actions').querySelectorAll('button');
  assert.equal(cancel.textContent, 'Annuler');
  assert.equal(submit.textContent, 'Créer');
  assert.equal(submit.getAttribute('type'), 'submit');
  assert.equal(cancel.getAttribute('type'), 'button');

  const form = dialog().querySelector('.sb-category-form');
  input.value = '   ';
  form.dispatch('submit');
  await settleMany();
  assert.ok(dialog(), 'an empty name keeps the dialog');
  assert.equal(writes().length, 0);
  assert.equal(toastMessages().length, 1);

  shell.routes.set('POST /overlay/soundboard/categories', httpError(409, 'category_name_taken'));
  input.value = 'Mèmes';
  form.dispatch('submit');
  await settleMany();
  assert.ok(dialog(), 'a taken name keeps the dialog');

  shell.routes.set('POST /overlay/soundboard/categories', (body) => ({ ok: true, status: 201, body: { category: { id: 'c-n', name: body.name, position: 2, randomAccelerator: null } } }));
  input.value = '  Ambiances ';
  form.dispatch('submit');
  await settleMany();
  assert.deepEqual(writes().at(-1), { method: 'POST', path: '/overlay/soundboard/categories', body: { name: 'Ambiances' } });
  assert.equal(dialogRoot().children.length, 0);
  assert.equal(section('c-n').querySelector('.sb-section-title').textContent, 'Ambiances');

  viewRoot.querySelector('.sb-new-category').click();
  await settle();
  dialog().querySelector('.actions').querySelectorAll('button')[0].click();
  assert.equal(dialogRoot().children.length, 0, 'cancel closes');
});

test('the menu of a category offers what fits its place and its random shortcut', async () => {
  await open();
  section('c-m').querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });
  assert.equal(document.body.querySelector('.ctx-menu').querySelector('.ctx-heading').textContent, 'Mèmes');
  assert.deepEqual(labels(), ['Renommer…', 'Changer le raccourci aléatoire', 'Retirer le raccourci aléatoire', 'Descendre', 'Supprimer…']);
  closeContextMenu();
  section('c-b').querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });
  assert.deepEqual(labels(), ['Renommer…', 'Définir un raccourci aléatoire', 'Monter', 'Supprimer…']);
  assert.ok(menuItems().at(-1).node.classList.contains('is-danger'));
});

test('a category is renamed, moved, cleared and deleted from its menu', async () => {
  await open();
  const menu = (id) => section(id).querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });

  menu('c-m');
  choose('Renommer…');
  await settle();
  assert.equal(dialog().querySelector('h2').textContent, 'Renommer la catégorie');
  const input = dialog().querySelector('input');
  assert.equal(input.value, 'Mèmes');
  assert.equal(dialog().querySelector('.actions').querySelectorAll('button')[1].textContent, 'Renommer');
  input.value = 'Mèmes cultes';
  dialog().querySelector('.sb-category-form').dispatch('submit');
  await settleMany();
  assert.deepEqual(writes().at(-1), { method: 'PATCH', path: '/overlay/soundboard/categories/c-m', body: { name: 'Mèmes cultes' } });
  assert.equal(section('c-m').querySelector('.sb-section-title').textContent, 'Mèmes cultes');

  menu('c-m');
  choose('Retirer le raccourci aléatoire');
  await settleMany();
  assert.deepEqual(writes().at(-1), { method: 'PATCH', path: '/overlay/soundboard/categories/c-m', body: { randomAccelerator: null } });
  assert.equal(section('c-m').querySelector('.sb-section-key'), null);

  menu('c-m');
  choose('Descendre');
  await settleMany();
  assert.deepEqual(writes().at(-1).body.categories, ['c-b', 'c-m']);
  menu('c-m');
  choose('Monter');
  await settleMany();
  assert.deepEqual(writes().at(-1).body.categories, ['c-m', 'c-b']);

  menu('c-b');
  choose('Supprimer…');
  await settle();
  assert.equal(dialog().querySelector('h2').textContent, 'Supprimer « Bruitages » ?');
  assert.match(dialog().querySelector('p').textContent, /sans catégorie/);
  const confirm = dialog().querySelector('.actions').querySelectorAll('button')[1];
  assert.equal(confirm.textContent, 'Supprimer');
  confirm.click();
  await settleMany();
  assert.deepEqual(writes().at(-1), { method: 'DELETE', path: '/overlay/soundboard/categories/c-b', body: null });
  assert.equal(section('c-b'), null);
  assert.ok(section('').querySelector('.sb-pad[data-item-id="s-door"]'), 'its sounds stay, unsorted');
});

test('a category gets a random shortcut checked by the shell', async () => {
  await open();
  shell.answers.set('soundboard_check_accelerator', { ok: true });
  section('c-b').querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });
  choose('Définir un raccourci aléatoire');
  await settle();
  const head = section('c-b').querySelector('.sb-section-head');
  assert.ok(head.querySelector('.sb-shortcut.is-capturing'), 'the section records');
  key('2', 50, { ctrlKey: true });
  await settleMany();
  const check = shell.commands.find((entry) => entry.name === 'soundboard_check_accelerator');
  assert.equal(check.payload.accelerator, 'CommandOrControl+2');
  assert.equal(check.payload.categoryId, 'c-b');
  assert.deepEqual(writes().at(-1), { method: 'PATCH', path: '/overlay/soundboard/categories/c-b', body: { randomAccelerator: 'CommandOrControl+2' } });
  assert.equal(section('c-b').querySelector('.sb-section-head').querySelector('.sb-section-key').textContent, 'Ctrl + 2');
});

// --- Sound menu ---------------------------------------------------------------------------

test('the menu of a sound plays, opens, favorites and puts it back in the default section', async () => {
  await open();
  const menu = (id) => pad(id).dispatch('contextmenu', { clientX: 5, clientY: 5 });
  menu('s-boom');
  assert.equal(document.body.querySelector('.ctx-menu').querySelector('.ctx-heading').textContent, 'Vine boom');
  assert.deepEqual(labels(), ['Jouer dans le micro', 'Réglages du son', 'Retirer des favoris', 'Remettre dans « Sans catégorie »']);
  assert.ok(document.body.querySelector('.ctx-menu').querySelector('.ctx-sep'));
  choose('Jouer dans le micro');
  await settle();
  assert.deepEqual(shell.commands.at(-1), { name: 'soundboard_play', payload: { itemId: 's-boom' } });

  menu('s-bruh');
  assert.equal(labels()[2], 'Ajouter aux favoris');
  choose('Ajouter aux favoris');
  await settle();
  assert.deepEqual(writes().at(-1), { method: 'PUT', path: '/overlay/media-board/items/s-bruh/favorite', body: { favorite: true } });

  menu('s-bruh');
  choose('Réglages du son');
  await settle();
  assert.equal(detailPart('.hp-page-title').textContent, 'Bruh');

  menu('s-door');
  choose('Remettre dans « Sans catégorie »');
  await settleMany();
  assert.deepEqual(writes().filter((call) => call.path === '/overlay/soundboard/entries/s-door').at(-1), {
    method: 'PUT',
    path: '/overlay/soundboard/entries/s-door',
    body: { categoryId: null, volume: 100, accelerator: null },
  });
  assert.ok(toastMessages().includes('« Porte qui grince » remis dans « Sans catégorie ».'));
  assert.ok(pad('s-door'), 'the sound stays in the soundboard');

  // A sound with no category has nothing to put back.
  menu('s-loose');
  assert.deepEqual(labels(), ['Jouer dans le micro', 'Réglages du son', 'Ajouter aux favoris']);
  assert.equal(document.body.querySelector('.ctx-menu').querySelector('.ctx-sep'), null);
});

test('a read-only sound menu only plays and opens', async () => {
  await open({ guestMode: true });
  pad('s-boom').dispatch('contextmenu', { clientX: 5, clientY: 5 });
  assert.deepEqual(labels(), ['Jouer dans le micro', 'Réglages du son']);
  assert.equal(document.body.querySelector('.ctx-menu').querySelector('.ctx-sep'), null);
});

// --- Refusals, flags and edges --------------------------------------------------------

test('every edit the server or the engine refuses is said as an error', async () => {
  const menu = (id) => section(id).querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });
  const refused = httpError(503, 'unavailable');
  const cases = [
    ['window place', 'PUT /overlay/soundboard/order', async () => {
      await openDetail('s-boom');
      detailPart('.sb-move').querySelectorAll('.btn').find((node) => node.textContent.includes('Descendre')).click();
    }],
    ['window volume', 'PUT /overlay/soundboard/entries/s-boom', async () => {
      await openDetail('s-boom');
      detailPart('.sb-volume').value = '60';
      detailPart('.sb-volume').dispatch('change');
    }],
    ['window category', 'PUT /overlay/soundboard/entries/s-boom', async () => {
      await openDetail('s-boom');
      detailPart('.sb-category').value = 'c-b';
      detailPart('.sb-category').dispatch('change');
    }],
    ['window favorite', 'PUT /overlay/media-board/items/s-boom/favorite', async () => {
      await openDetail('s-boom');
      detailPart('.hp-fav').click();
    }],
    ['sound menu favorite', 'PUT /overlay/media-board/items/s-boom/favorite', async () => {
      await open();
      pad('s-boom').dispatch('contextmenu', { clientX: 5, clientY: 5 });
      choose('Retirer des favoris');
    }],
    ['category menu move', 'PUT /overlay/soundboard/order', async () => {
      await open();
      menu('c-m');
      choose('Descendre');
    }],
    ['category delete', 'DELETE /overlay/soundboard/categories/c-b', async () => {
      await open();
      menu('c-b');
      choose('Supprimer…');
      await settle();
      dialog().querySelector('.actions').querySelectorAll('button')[1].click();
    }],
    ['random of a section', 'soundboard_random', async () => {
      await open();
      section('c-m').querySelector('.sb-random').click();
    }],
  ];
  for (const [name, route, act] of cases) {
    await harness.reset();
    closeContextMenu();
    if (route.startsWith('soundboard_')) {
      shell.answers.set(route, 'no_engine');
    } else {
      shell.routes.set(route, refused);
    }
    await act();
    await settleMany(10);
    const toasts = harness.toasts();
    assert.equal(toasts.length, 1, `${name}: one toast (${toasts.map((entry) => entry.message).join(' | ')})`);
    assert.equal(toasts[0].error, true, `${name}: said as an error`);
  }
});

test('a capture refusal is said as an error, a success says nothing', async () => {
  shell.answers.set('soundboard_check_accelerator', { ok: true });
  await openDetail('s-bruh');
  detailPart('.sb-shortcut').click();
  await settle();
  key('!', 223);
  assert.deepEqual(harness.toasts(), [{ message: UNSUPPORTED_KEY_MESSAGE, error: true }]);
  key('5', 53, { ctrlKey: true });
  await settleMany();
  assert.equal(writes().at(-1).body.accelerator, 'CommandOrControl+5');
  assert.equal(harness.toasts().length, 1, 'a saved shortcut adds no toast');
  // A sound played from the window says nothing either.
  detailPart('.hp-page-send').click();
  await settleMany();
  assert.equal(harness.toasts().length, 1);
});

test('a write that lands after a guild switch says nothing', async () => {
  let release;
  shell.routes.set('PUT /overlay/soundboard/entries/s-boom', () => new Promise((resolve) => (release = resolve)));
  await openDetail('s-boom');
  detailPart('.sb-volume').value = '60';
  detailPart('.sb-volume').dispatch('change');
  await settle();
  state.activeGuildId = '222';
  state.guilds.push({ membership: { guildId: '222', guildName: 'Autre', role: 'member', guestMode: false, muted: false }, connection: { status: 'connected', sessionMode: 'normal' } });
  harness.view.renderSoundboard();
  await settleMany();
  release({ ok: true, status: 200, body: {} });
  await settleMany();
  assert.deepEqual(harness.toasts(), []);
});

test('leaving the guild page drops the capture as leaving the tab does', async () => {
  await openDetail('s-bruh');
  detailPart('.sb-shortcut').click();
  await settle();
  state.page = 'settings';
  assert.equal(key('2', 50, { ctrlKey: true }), true, 'the key reaches the page');
  state.page = 'guild';
  key('3', 51, { ctrlKey: true });
  await settleMany();
  assert.equal(writes().length, 0);
});

test('the capture hears the keys before the page does', async () => {
  const heard = [];
  const pageListener = (event) => heard.push(event.key);
  window.addEventListener('keydown', pageListener);
  try {
    await openDetail('s-bruh');
    detailPart('.sb-shortcut').click();
    await settle();
    key('Escape', 27);
    assert.deepEqual(heard, [], 'Escape cancels the capture without reaching the page');
    key('Escape', 27);
    assert.deepEqual(heard, ['Escape'], 'without a capture the page hears its keys');
  } finally {
    window.removeEventListener('keydown', pageListener);
  }
});

test('only the shortcut being recorded shows the recording', async () => {
  // A category whose id is also a sound's: what is recorded is told apart
  // by its kind as well.
  shell.body = () => {
    const body = soundboardBody();
    body.categories[1] = { ...body.categories[1], id: 's-bruh' };
    body.entries[2].categoryId = 's-bruh';
    return body;
  };
  await openDetail('s-bruh');
  detailPart('.sb-shortcut').click();
  await settle();
  assert.ok(detailPart('.sb-shortcut.is-capturing'));
  assert.equal(section('s-bruh').querySelector('.sb-shortcut'), null, 'the category of the same id is not recording');
  key('Escape', 27);
  detailPart('.hp-back').click();
  await settle();

  section('c-m').querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });
  choose('Changer le raccourci aléatoire');
  await settle();
  assert.ok(section('c-m').querySelector('.sb-shortcut.is-capturing'));
  assert.equal(section('s-bruh').querySelector('.sb-shortcut'), null, 'another category is not recording');
});

test('a read-only window cannot define a shortcut either', async () => {
  await openDetail('s-bruh', { guestMode: true });
  const empty = detailPart('.sb-shortcut');
  assert.ok(empty.classList.contains('is-empty'));
  assert.equal(empty.disabled, true);
});

test('a refused shortcut does not remember the character typed', async () => {
  const stored = new Map();
  const realStorage = globalThis.localStorage;
  globalThis.localStorage = {
    getItem: (name) => (stored.has(name) ? stored.get(name) : null),
    setItem: (name, value) => stored.set(name, String(value)),
    removeItem: (name) => stored.delete(name),
  };
  try {
    shell.answers.set('soundboard_check_accelerator', { ok: false, conflict: { source: 'board', label: 'Ouvrir la board' } });
    await openDetail('s-bruh');
    detailPart('.sb-shortcut').click();
    await settle();
    key('ä', 65, { ctrlKey: true });
    await settleMany();
    assert.equal(writes().length, 0);
    assert.equal(harness.toasts().at(-1).error, true);
    assert.equal(stored.size, 0, 'nothing remembered for a shortcut that was not saved');
  } finally {
    globalThis.localStorage = realStorage;
  }
});

test('the search field gets its caret back after a repaint', async () => {
  await open();
  const field = viewRoot.querySelector('.sb-search');
  field.value = 'boom';
  field.dispatch('input');
  field.focus();
  field.selectionStart = 2;
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settleMany();
  const repainted = viewRoot.querySelector('.sb-search');
  assert.notEqual(repainted, field);
  assert.equal(repainted.selectionStart, 2);
  assert.equal(repainted.selectionEnd, 2);

  // A setting of the window has no caret to put back.
  await openDetail('s-boom');
  const volume = detailPart('.sb-volume');
  volume.focus();
  volume.value = '60';
  volume.dispatch('change');
  await settleMany();
  assert.equal(detailPart('.sb-volume').selectionStart, undefined);
});

test('a focused button that leaves with its category breaks nothing', async () => {
  await openDetail('s-boom');
  detailPart('.sb-reset').focus();
  detailPart('.sb-reset').click();
  await settleMany();
  assert.equal(detailPart('.sb-reset'), null, 'the button left with the category');
  assert.ok(harness.detailWindow(), 'the window stays on the sound');
  assert.ok(harness.toastMessages().includes('« Vine boom » remis dans « Sans catégorie ».'));
});

test('a sound without a title of its own takes its board name', async () => {
  shell.body = () => {
    const body = soundboardBody();
    body.entries[1].item.title = null;
    body.entries[2].item.title = '';
    body.entries[3].item = null;
    return body;
  };
  await open({
    items: [
      { id: 's-boom', title: 'Boom (board)', media: { kind: 'audio' } },
      { id: 's-bruh', title: 'Bruh (board)', media: { kind: 'audio' } },
      { id: 's-door', title: null, media: { kind: 'audio', sourceUrl: 'https://www.example.com/porte.mp3' } },
    ],
  });
  const name = (itemId) => pad(itemId).querySelector('.sb-pad-title').textContent;
  assert.equal(name('s-bruh'), 'Bruh (board)');
  assert.equal(name('s-door'), 'example.com');
  assert.equal(name('s-boom'), 'Vine boom', 'its own title wins over the board name');
  assert.ok(name('s-loose').length > 0, 'a sound out of the board still has a name');
});

test('a board change re-reads the soundboard of the open tab', async () => {
  await open();
  const reads = () => shell.calls.filter((call) => call.method === 'GET').length;
  const before = reads();
  emit('overlay://board-changed', { guildId: '111', itemId: 's-boom', change: 'deleted' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settleMany();
  assert.equal(reads(), before + 1);
});

test('the window names its rows and says only what it knows of the sound', async () => {
  shell.body = () => {
    const body = soundboardBody();
    body.entries[1].item.durationSec = null;
    return body;
  };
  await openDetail('s-bruh');
  assert.deepEqual(
    detailPart('.hp-page-facts').querySelectorAll('dt').map((node) => node.textContent),
    ['Volume', 'Raccourci', 'Catégorie'],
  );
  assert.equal(detailPart('.hp-page-kicker').textContent, 'Audio');
  assert.deepEqual(
    detailPart('.hp-page-secondary').querySelectorAll('button').map((node) => node.textContent),
    ['Monter', 'Descendre', 'Remettre dans « Sans catégorie »'],
    'the place buttons and the reset to the default section are the secondary actions',
  );
});
