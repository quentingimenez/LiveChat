// Soundboard tab — the view (views/soundboard.js) over a fake DOM.
//
// What this file protects, with the shell (`guild_api`, the engine and
// shortcut commands, the `overlay://…` events) replaced by a recorder:
//  - a guest sees why the tab is empty, and nothing is asked of the server;
//  - a member sees the categories in order with their sounds, the shortcut of
//    each sound, the lost ones marked and counted for the header badge;
//  - a click on a sound plays it into the microphone, an engine refusal is a
//    toast, and the transport buttons send their commands;
//  - the playback and cache pushes repaint the sounds in place (same nodes:
//    a drag or a focused control survives ten updates a second);
//  - a read-only session can play but sees no editing control;
//  - the search, the favorites chip and the sort filter the sounds, and
//    dragging is only offered on the member's own order;
//  - a drop sends the new order, the drawer sends the volume with every
//    other setting and removes a sound, the shortcut capture is checked by
//    the shell first;
//  - the add dialog lists the board's audios and videos and adds one;
//  - `overlay://soundboard-changed` re-reads the soundboard of this guild;
//  - the router and the header hear each repaint with its kind (a local
//    choice is 'view'), and a listener that stopped hears nothing more.
//
// soundboard.js runs for real over helpers/fake-editor-dom.mjs; only the
// shell answers are stand-ins (helpers/soundboard-harness.mjs).

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness, httpError } from './helpers/soundboard-harness.mjs';

const harness = await createSoundboardHarness();
after(() => harness.dom.restore());
const { shell, emit, state, view, viewRoot, open, settle, pads, pad, section, drawerPart, writes, toastMessages } = harness;

beforeEach(() => harness.reset());

// --- Tests ----------------------------------------------------------------

test('a guest sees why the soundboard is empty and the server is never asked', async () => {
  await open({ role: 'guest', guestMode: true });
  assert.equal(pads().length, 0);
  assert.ok(viewRoot.querySelector('.sb-unavailable'));
  assert.match(viewRoot.textContent, /membres/);
  assert.equal(shell.calls.length, 0);
  // No badge on a tab the guest cannot use, whatever the shell reports.
  emit('overlay://shortcut-conflicts', [{ accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'conflict' }]);
  await settle();
  assert.equal(view.soundboardTabCount(), 0);
});

test('a member sees the categories in order with their sounds and shortcuts', async () => {
  await open();
  assert.deepEqual(shell.calls[0], { method: 'GET', path: '/overlay/soundboard', body: null });
  const titles = viewRoot.querySelectorAll('.sb-section-title').map((node) => node.textContent);
  assert.deepEqual(titles, ['Mèmes', 'Bruitages', 'Sans catégorie']);
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-boom', 's-bruh', 's-door', 's-loose']);
  assert.ok(pad('s-boom').textContent.includes('Ctrl + 1'), pad('s-boom').textContent);
  assert.match(pad('s-boom').textContent, /80/);
  assert.equal(pad('s-boom').getAttribute('draggable'), 'true');
  // The random shortcut of the category is shown on its header.
  assert.ok(viewRoot.querySelector('.sb-section[data-category-id="c-m"]').textContent.includes('Ctrl + Alt + M'));
  assert.ok(!viewRoot.querySelector('.sb-section[data-category-id="c-b"]').textContent.includes('Ctrl'));
});

test('a lost shortcut is marked on its sound and counted for the header', async () => {
  await open();
  emit('overlay://shortcut-conflicts', [
    { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' },
    { accelerator: 'F9', source: 'media_binding', itemId: 'v-1', reason: 'conflict' },
  ]);
  await settle();
  assert.equal(view.soundboardTabCount(), 1);
  assert.ok(pad('s-boom').querySelector('.sb-pad-key.is-lost'));
  assert.ok(!pad('s-bruh').querySelector('.is-lost'));
  assert.match(viewRoot.querySelector('.sb-lost').textContent, /1/);
  emit('overlay://shortcut-conflicts', []);
  await settle();
  assert.equal(view.soundboardTabCount(), 0);
  assert.equal(viewRoot.querySelector('.sb-lost'), null);
});

test('a click on a sound plays it, an engine refusal is a toast', async () => {
  await open();
  pad('s-bruh').querySelector('.sb-pad-play').click();
  await settle();
  assert.deepEqual(shell.commands.at(-1), { name: 'soundboard_play', payload: { itemId: 's-bruh' } });
  shell.answers.set('soundboard_play', 'not_cached');
  pad('s-door').querySelector('.sb-pad-play').click();
  await settle();
  assert.ok(toastMessages().some((message) => /téléchargement/.test(message)));
});

test('the transport buttons send their commands', async () => {
  await open();
  const sent = [];
  for (const action of ['previous', 'pause_toggle', 'stop', 'replay', 'next', 'random']) {
    viewRoot.querySelector(".sb-transport").querySelector(`[data-action="${action}"]`).click();
    await settle();
    sent.push([shell.commands.at(-1).name, shell.commands.at(-1).payload]);
  }
  assert.deepEqual(sent, [
    ['soundboard_previous', {}],
    ['soundboard_pause_toggle', {}],
    ['soundboard_stop', {}],
    ['soundboard_replay', {}],
    ['soundboard_next', {}],
    ['soundboard_random', { categoryId: null }],
  ]);
  section('c-b').querySelector('.sb-random').click();
  await settle();
  assert.deepEqual(shell.commands.at(-1), { name: 'soundboard_random', payload: { categoryId: 'c-b' } });
});

test('playback and cache pushes repaint the sounds in place', async () => {
  await open();
  const boom = pad('s-boom');
  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 1500, durationMs: 3000, paused: false }], mode: 'cut' });
  assert.equal(pad('s-boom'), boom, 'the same node is updated');
  assert.ok(boom.classList.contains('is-playing'));
  assert.equal(boom.querySelector('.sb-pad-progress-fill').style.transform, 'scaleX(0.5)');
  assert.match(viewRoot.querySelector('.sb-now-title').textContent, /Vine boom/);
  emit('overlay://soundboard-playback', { playing: [{ itemId: 's-boom', positionMs: 1500, durationMs: 3000, paused: true }], mode: 'cut' });
  assert.ok(boom.classList.contains('is-paused'));
  emit('overlay://soundboard-playback', { playing: [], mode: 'cut' });
  assert.ok(!boom.classList.contains('is-playing'));
  assert.ok(!boom.classList.contains('is-paused'));
  assert.equal(boom.querySelector('.sb-pad-progress-fill').style.transform, 'scaleX(0)');

  emit('overlay://soundboard-cache', { items: { 's-boom': 'ready', 's-bruh': 'pending', 's-door': 'failed' } });
  assert.equal(pad('s-boom'), boom);
  assert.ok(pad('s-bruh').classList.contains('is-pending'));
  assert.ok(pad('s-door').classList.contains('is-failed'));
  assert.ok(!boom.classList.contains('is-pending'));
  emit('overlay://soundboard-cache', { items: { 's-bruh': 'ready' } });
  assert.ok(!pad('s-bruh').classList.contains('is-pending'));
});

test('a read-only session plays but sees no editing control', async () => {
  await open({ guestMode: true });
  assert.ok(viewRoot.querySelector('.sb-readonly'));
  assert.equal(viewRoot.querySelector('.sb-add'), null);
  assert.equal(viewRoot.querySelector('.sb-new-category'), null);
  assert.equal(pad('s-boom').getAttribute('draggable'), null);
  pad('s-boom').querySelector('.sb-pad-play').click();
  await settle();
  assert.equal(shell.commands.at(-1).name, 'soundboard_play');
  pad('s-boom').querySelector('.sb-pad-more').click();
  await settle();
  const drawer = viewRoot.querySelector('.sb-drawer');
  assert.ok(drawer);
  assert.equal(drawer.querySelector('.sb-volume').disabled, true);
  assert.equal(drawer.querySelector('.sb-remove'), null);
});

test('the search, the favorites and the sort filter the sounds and stop the drag', async () => {
  await open();
  const search = viewRoot.querySelector('.sb-search');
  search.value = 'eclat';
  search.dispatch('input');
  await settle();
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-loose']);
  assert.equal(pad('s-loose').getAttribute('draggable'), null);
  const cleared = viewRoot.querySelector('.sb-search');
  cleared.value = '';
  cleared.dispatch('input');
  await settle();
  viewRoot.querySelector('.sb-favorites').click();
  await settle();
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-boom']);
  viewRoot.querySelector('.sb-favorites').click();
  await settle();
  const sort = viewRoot.querySelector('.sb-sort');
  sort.value = 'title';
  sort.dispatch('change');
  await settle();
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-bruh', 's-boom', 's-door', 's-loose']);
  assert.equal(pad('s-boom').getAttribute('draggable'), null);
  const back = viewRoot.querySelector('.sb-sort');
  back.value = 'custom';
  back.dispatch('change');
  await settle();
  assert.equal(pad('s-boom').getAttribute('draggable'), 'true');
});

test('a drop sends the new order', async () => {
  await open();
  const data = new Map();
  const dataTransfer = { setData: (type, value) => data.set(type, value), getData: (type) => data.get(type) || '', effectAllowed: '', dropEffect: '' };
  pad('s-door').dispatch('dragstart', { dataTransfer });
  // Dropped on the left half of « Vine boom »: before it.
  pad('s-boom').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  for (let index = 0; index < 4; index += 1) {
    await settle();
  }
  assert.deepEqual(writes().map((call) => [call.method, call.path, call.body]), [
    ['PUT', '/overlay/soundboard/entries/s-door', { categoryId: 'c-m', volume: 100, accelerator: null }],
    ['PUT', '/overlay/soundboard/order', { categories: ['c-m', 'c-b'], entries: ['s-door', 's-boom', 's-bruh', 's-loose'] }],
  ]);
  assert.deepEqual(pads().map((node) => node.dataset.itemId), ['s-door', 's-boom', 's-bruh', 's-loose']);
});

test('the drawer sends the volume with every other setting and removes a sound', async () => {
  await open();
  pad('s-boom').querySelector('.sb-pad-more').click();
  await settle();
  const volume = drawerPart('.sb-volume');
  assert.equal(volume.value, '80');
  volume.value = '140';
  volume.dispatch('change');
  await settle();
  assert.deepEqual(writes()[0], { method: 'PUT', path: '/overlay/soundboard/entries/s-boom', body: { categoryId: 'c-m', volume: 140, accelerator: 'Ctrl+1' } });

  const category = drawerPart('.sb-category');
  category.value = 'c-b';
  category.dispatch('change');
  for (let index = 0; index < 4; index += 1) {
    await settle();
  }
  assert.deepEqual(writes()[1].body, { categoryId: 'c-b', volume: 140, accelerator: 'Ctrl+1' });
  assert.equal(writes()[2].path, '/overlay/soundboard/order');

  drawerPart('.sb-remove').click();
  await settle();
  assert.deepEqual(writes().at(-1), { method: 'DELETE', path: '/overlay/soundboard/entries/s-boom', body: null });
  assert.equal(pad('s-boom'), null);
  assert.equal(viewRoot.querySelector('.sb-drawer'), null);
});

test('a captured shortcut is checked by the shell before it is saved', async () => {
  await open();
  shell.answers.set('soundboard_check_accelerator', { ok: false, conflict: { source: 'shortcut', label: 'Stop' } });
  pad('s-bruh').querySelector('.sb-pad-more').click();
  await settle();
  drawerPart('.sb-shortcut').click();
  await settle();
  assert.ok(drawerPart('.sb-shortcut.is-capturing'));
  window.dispatch('keydown', { key: '2', keyCode: 50, ctrlKey: true, altKey: false, shiftKey: false, metaKey: false });
  for (let index = 0; index < 3; index += 1) {
    await settle();
  }
  assert.deepEqual(shell.commands.at(-1), { name: 'soundboard_check_accelerator', payload: { accelerator: 'CommandOrControl+2', itemId: 's-bruh' } });
  assert.equal(writes().length, 0);
  assert.ok(toastMessages().some((message) => /Stop/.test(message)));

  shell.answers.set('soundboard_check_accelerator', { ok: true });
  drawerPart('.sb-shortcut').click();
  await settle();
  window.dispatch('keydown', { key: '2', keyCode: 50, ctrlKey: true, altKey: false, shiftKey: false, metaKey: false });
  for (let index = 0; index < 3; index += 1) {
    await settle();
  }
  assert.deepEqual(writes()[0], { method: 'PUT', path: '/overlay/soundboard/entries/s-bruh', body: { categoryId: 'c-m', volume: 100, accelerator: 'CommandOrControl+2' } });
  // Escape alone cancels a capture without saving.
  drawerPart('.sb-shortcut').click();
  await settle();
  window.dispatch('keydown', { key: 'Escape', keyCode: 27, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false });
  await settle();
  assert.equal(writes().length, 1);
  assert.equal(drawerPart('.sb-shortcut.is-capturing'), null);
});

test('the add dialog lists the board audios and videos and adds one', async () => {
  await open();
  viewRoot.querySelector('.sb-add').click();
  await settle();
  const dialog = document.getElementById('dialog-root');
  const rows = dialog.querySelectorAll('.sb-pick');
  assert.deepEqual(rows.map((node) => node.dataset.itemId), ['v-1', 'a-2']);
  shell.routes.set('PUT /overlay/soundboard/entries/a-2', httpError(422, 'not_audible'));
  dialog.querySelector('.sb-pick[data-item-id="a-2"]').querySelector('button').click();
  for (let index = 0; index < 3; index += 1) {
    await settle();
  }
  assert.ok(toastMessages().some((message) => /audio|vidéo/.test(message)));
  dialog.querySelector('.sb-pick[data-item-id="v-1"]').querySelector('button').click();
  for (let index = 0; index < 3; index += 1) {
    await settle();
  }
  assert.deepEqual(writes().at(-1), { method: 'PUT', path: '/overlay/soundboard/entries/v-1', body: { categoryId: null, volume: 100, accelerator: null } });
});

test('an untitled board media keeps the name the board gives it', async () => {
  await open();
  state.items = [...state.items, { id: 'v-2', title: null, media: { kind: 'video', durationSec: 4, sourceUrl: 'https://www.tiktok.com/@x/video/7' } }];
  viewRoot.querySelector('.sb-add').click();
  await settle();
  const row = document.getElementById('dialog-root').querySelector('.sb-pick[data-item-id="v-2"]');
  assert.equal(row.querySelector('.sb-pick-title').textContent, 'tiktok.com');
});

test('subscribers hear each repaint with its kind until they stop', async () => {
  await open();
  const kinds = [];
  const stop = view.subscribeSoundboard((kind) => kinds.push(kind));
  emit('overlay://shortcut-conflicts', [{ accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'conflict' }]);
  // Opening the drawer is a local choice: nothing changed on the server.
  pad('s-boom').querySelector('.sb-pad-more').click();
  await settle();
  assert.deepEqual(kinds, ['conflicts', 'view']);
  stop();
  emit('overlay://shortcut-conflicts', []);
  drawerPart('.sb-drawer-close').click();
  await settle();
  assert.deepEqual(kinds, ['conflicts', 'view'], 'a stopped listener hears nothing');
});

test('a soundboard change of this guild re-reads it', async () => {
  await open();
  const before = shell.calls.filter((call) => call.method === 'GET').length;
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settle();
  assert.equal(shell.calls.filter((call) => call.method === 'GET').length, before + 1);
});

test('a server change landing while someone types keeps the search field focused', async () => {
  await open();
  const field = viewRoot.querySelector('.sb-search');
  field.value = 'boo';
  field.dispatch('input');
  field.focus();
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  await settle();
  const repainted = viewRoot.querySelector('.sb-search');
  assert.notEqual(repainted, field, 'the toolbar was repainted');
  assert.equal(repainted.value, 'boo');
  assert.equal(document.activeElement, repainted);
});

test('a board card of an audio or a video can be added, an image cannot', async () => {
  await open();
  assert.equal(view.canAddToSoundboard({ id: 'v-1', media: { kind: 'video' } }), true);
  assert.equal(view.canAddToSoundboard({ id: 's-boom', media: { kind: 'audio' } }), false);
  assert.equal(view.canAddToSoundboard({ id: 'i-1', media: { kind: 'image' } }), false);
  await view.addToSoundboard({ id: 'v-1', title: 'Chat qui tombe', media: { kind: 'video' } });
  assert.deepEqual(writes().at(-1).path, '/overlay/soundboard/entries/v-1');
});
