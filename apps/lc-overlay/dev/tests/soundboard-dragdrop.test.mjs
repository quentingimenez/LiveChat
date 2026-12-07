// Soundboard tab — reordering by drag and drop.
//
// What this file protects, over views/soundboard.js and a recorder in place
// of the shell (helpers/soundboard-harness.mjs):
//  - a dragged sound or category is marked, a sound carries its id in the
//    drag data, and neither carries plain text (dropped into a text field it
//    pastes nothing);
//  - a sound dragged over another shows on which side it will land, over the
//    empty space of a section that it will go at its end; the marks never
//    pile up and leave with the drag;
//  - the drop lands before the pad (left half), before the next pad (right
//    half) or at the end of the section; a category header takes another
//    category before (top half) or after it (bottom half);
//  - what is not a sound (or not a category, for a header) is refused, and a
//    drop without a dragged sound does nothing;
//  - the dragged sound is read from the drag data, or from the drag this
//    window started when the data is not readable.
//
// The fake DOM gives every element an 800 × 480 box at the origin: x < 400
// is the left half, y < 240 the top half. It does not bubble events: what a
// handler did to the event is read on the event itself (`fire`).

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness, httpError, soundboardBody } from './helpers/soundboard-harness.mjs';

const harness = await createSoundboardHarness();
after(() => harness.dom.restore());
const { shell, viewRoot, open, settleMany, pads, pad, section, writes } = harness;

beforeEach(() => harness.reset());

function transfer() {
  const data = new Map();
  return {
    data,
    effectAllowed: '',
    dropEffect: '',
    setData: (type, value) => data.set(type, value),
    getData: (type) => data.get(type) || '',
  };
}

// Dispatches `type` on `node` and returns the event, to read what the
// handler did to it (defaultPrevented, propagationStopped).
function fire(node, type, props = {}) {
  const event = { type, ...props };
  node.dispatchEvent(event);
  return event;
}

const ids = (nodes) => nodes.map((node) => node.dataset.itemId);
const order = () => ids(pads());
const sectionOrder = (categoryId) => ids(section(categoryId).querySelectorAll('.sb-pad'));
const MARKS = ['is-drop-before', 'is-drop-after', 'is-drop-into'];
const marks = () => viewRoot.querySelectorAll('*').filter((node) => MARKS.some((name) => node.classList && node.classList.contains(name)));
const head = (categoryId) => section(categoryId).querySelector('.sb-section-head');
const titles = () => viewRoot.querySelectorAll('.sb-section-title').map((node) => node.textContent);
const entryWrites = (itemId) => writes().filter((call) => call.path === `/overlay/soundboard/entries/${itemId}`);
const orderWrites = () => writes().filter((call) => call.path === '/overlay/soundboard/order');

function threeCategories() {
  const body = soundboardBody();
  body.categories.push({ id: 'c-x', name: 'Vide', position: 2, randomAccelerator: null });
  return body;
}

test('a dragged sound is marked and carries its id, without plain text', async () => {
  await open();
  assert.equal(pad('s-door').getAttribute('draggable'), 'true');
  const dataTransfer = transfer();
  pad('s-door').dispatch('dragstart', { dataTransfer });
  assert.equal(dataTransfer.effectAllowed, 'move');
  assert.equal(dataTransfer.data.get('text/plain'), '');
  assert.deepEqual([...dataTransfer.data.values()].filter(Boolean), ['s-door']);
  const type = [...dataTransfer.data.keys()].find((name) => dataTransfer.data.get(name) === 's-door');
  assert.match(type, /^application\/x-[a-z-]+$/, 'a type of its own, that no text field or other page reads');
  assert.ok(pad('s-door').classList.contains('is-dragging'));
  pad('s-boom').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 10 });
  assert.equal(marks().length, 1);
  pad('s-door').dispatch('dragend', { dataTransfer });
  assert.ok(!pad('s-door').classList.contains('is-dragging'));
  assert.equal(marks().length, 0, 'the marks leave with the drag');
  // The drag is over: a pad no longer takes it.
  assert.notEqual(fire(pad('s-boom'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
});

test('a drag without drag data still starts', async () => {
  await open();
  pad('s-door').dispatch('dragstart', {});
  assert.ok(pad('s-door').classList.contains('is-dragging'));
  assert.equal(fire(pad('s-boom'), 'dragover', { clientX: 10, clientY: 10 }).defaultPrevented, true);
  assert.ok(pad('s-boom').classList.contains('is-drop-before'));
});

test('a sound over another shows on which side it lands, one mark at a time', async () => {
  await open();
  const dataTransfer = transfer();
  pad('s-door').dispatch('dragstart', { dataTransfer });
  const left = fire(pad('s-boom'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 });
  assert.equal(left.defaultPrevented, true, 'the drop is allowed');
  assert.equal(left.propagationStopped, true, 'the section does not mark itself too');
  assert.equal(dataTransfer.dropEffect, 'move');
  assert.ok(pad('s-boom').classList.contains('is-drop-before'));
  pad('s-boom').dispatch('dragover', { dataTransfer, clientX: 700, clientY: 10 });
  assert.ok(pad('s-boom').classList.contains('is-drop-after'));
  assert.ok(!pad('s-boom').classList.contains('is-drop-before'));
  // The middle belongs to the right half.
  pad('s-boom').dispatch('dragover', { dataTransfer, clientX: 400, clientY: 10 });
  assert.ok(pad('s-boom').classList.contains('is-drop-after'));
  pad('s-boom').dispatch('dragover', { dataTransfer, clientX: 399, clientY: 10 });
  assert.ok(pad('s-boom').classList.contains('is-drop-before'));
  pad('s-bruh').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 10 });
  assert.deepEqual(ids(marks()), ['s-bruh']);
});

test('the empty space of a section shows that the sound goes at its end', async () => {
  await open();
  const dataTransfer = transfer();
  pad('s-boom').dispatch('dragstart', { dataTransfer });
  const grid = section('c-b').querySelector('.sb-grid');
  const over = fire(grid, 'dragover', { dataTransfer });
  assert.equal(over.defaultPrevented, true);
  assert.equal(dataTransfer.dropEffect, 'move');
  assert.ok(grid.classList.contains('is-drop-into'));
  pad('s-bruh').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 10 });
  assert.ok(!grid.classList.contains('is-drop-into'), 'one mark at a time');
  grid.dispatch('dragover', { dataTransfer });
  assert.deepEqual(marks(), [grid], 'the pad mark left');
  grid.dispatch('dragleave', {});
  assert.ok(!grid.classList.contains('is-drop-into'));
});

test('what is not a sound of this window is not taken', async () => {
  await open();
  const grid = section('c-m').querySelector('.sb-grid');
  assert.notEqual(fire(pad('s-boom'), 'dragover', { dataTransfer: transfer(), clientX: 10, clientY: 10 }).defaultPrevented, true);
  assert.notEqual(fire(grid, 'dragover', { dataTransfer: transfer() }).defaultPrevented, true);
  assert.equal(marks().length, 0);
  assert.notEqual(fire(pad('s-boom'), 'drop', { dataTransfer: transfer(), clientX: 10, clientY: 10 }).defaultPrevented, true);
  assert.notEqual(fire(grid, 'drop', { dataTransfer: transfer() }).defaultPrevented, true);
  await settleMany();
  assert.equal(writes().length, 0);

  // A category is not a sound: neither a pad nor the space of a section
  // takes it.
  const dataTransfer = transfer();
  head('c-b').dispatch('dragstart', { dataTransfer });
  assert.equal(dataTransfer.data.size, 1, 'a category carries no sound id');
  assert.notEqual(fire(pad('s-boom'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
  assert.notEqual(fire(grid, 'dragover', { dataTransfer }).defaultPrevented, true);
  assert.equal(marks().length, 0);
  assert.notEqual(fire(pad('s-boom'), 'drop', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true, 'a pad refuses a category');
  assert.notEqual(fire(grid, 'drop', { dataTransfer }).defaultPrevented, true, 'a section refuses a category');
  await settleMany();
  assert.equal(writes().length, 0);
});

test('a drop on the left half lands before the pad, on the right half before the next one', async () => {
  await open();
  let dataTransfer = transfer();
  pad('s-door').dispatch('dragstart', { dataTransfer });
  pad('s-boom').dispatch('dragover', { dataTransfer, clientX: 700, clientY: 10 });
  const drop = fire(pad('s-boom'), 'drop', { dataTransfer, clientX: 700, clientY: 10 });
  assert.equal(drop.defaultPrevented, true);
  assert.equal(drop.propagationStopped, true, 'the section does not take it too');
  assert.equal(marks().length, 0);
  await settleMany();
  assert.deepEqual(sectionOrder('c-m'), ['s-boom', 's-door', 's-bruh']);
  assert.equal(entryWrites('s-door').at(-1).body.categoryId, 'c-m');
  assert.deepEqual(orderWrites().at(-1).body.entries, ['s-boom', 's-door', 's-bruh', 's-loose']);

  // Left half: before the pad.
  dataTransfer = transfer();
  pad('s-bruh').dispatch('dragstart', { dataTransfer });
  pad('s-boom').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  await settleMany();
  assert.deepEqual(sectionOrder('c-m'), ['s-bruh', 's-boom', 's-door']);

  // Right half of the last pad: the end of its section.
  dataTransfer = transfer();
  pad('s-loose').dispatch('dragstart', { dataTransfer });
  pad('s-door').dispatch('drop', { dataTransfer, clientX: 700, clientY: 10 });
  await settleMany();
  assert.deepEqual(sectionOrder('c-m'), ['s-bruh', 's-boom', 's-door', 's-loose']);
  assert.equal(entryWrites('s-loose').at(-1).body.categoryId, 'c-m');
  assert.deepEqual(order(), ['s-bruh', 's-boom', 's-door', 's-loose']);

  // The drag ended with the drop: the next pad does not take it any more.
  assert.notEqual(fire(pad('s-boom'), 'dragover', { dataTransfer: transfer(), clientX: 10, clientY: 10 }).defaultPrevented, true);
});

test('a sound dropped on its own place changes nothing', async () => {
  await open();
  const dataTransfer = transfer();
  pad('s-bruh').dispatch('dragstart', { dataTransfer });
  pad('s-boom').dispatch('drop', { dataTransfer, clientX: 700, clientY: 10 });
  await settleMany();
  pad('s-bruh').dispatch('dragstart', { dataTransfer });
  pad('s-bruh').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  await settleMany();
  assert.deepEqual(writes(), []);
  assert.deepEqual(sectionOrder('c-m'), ['s-boom', 's-bruh']);
});

test('a sound dropped on the empty space of a section goes at its end', async () => {
  shell.body = threeCategories;
  await open();
  let dataTransfer = transfer();
  pad('s-boom').dispatch('dragstart', { dataTransfer });
  const grid = section('c-b').querySelector('.sb-grid');
  grid.dispatch('dragover', { dataTransfer });
  const drop = fire(grid, 'drop', { dataTransfer });
  assert.equal(drop.defaultPrevented, true);
  assert.equal(marks().length, 0);
  await settleMany();
  assert.deepEqual(sectionOrder('c-b'), ['s-door', 's-boom']);
  assert.equal(entryWrites('s-boom').at(-1).body.categoryId, 'c-b');

  dataTransfer = transfer();
  pad('s-bruh').dispatch('dragstart', { dataTransfer });
  const empty = section('c-x').querySelector('.sb-section-empty');
  assert.equal(empty.textContent, 'Glisse un son ici.');
  assert.equal(fire(empty, 'dragover', { dataTransfer }).defaultPrevented, true);
  assert.ok(empty.classList.contains('is-drop-into'));
  empty.dispatch('drop', { dataTransfer });
  await settleMany();
  assert.deepEqual(sectionOrder('c-x'), ['s-bruh']);
  assert.equal(entryWrites('s-bruh').at(-1).body.categoryId, 'c-x');

  dataTransfer = transfer();
  pad('s-door').dispatch('dragstart', { dataTransfer });
  section('').querySelector('.sb-grid').dispatch('drop', { dataTransfer });
  await settleMany();
  assert.deepEqual(sectionOrder(''), ['s-loose', 's-door']);
  assert.equal(entryWrites('s-door').at(-1).body.categoryId, null);
  // The drag ended with the drop.
  assert.notEqual(fire(section('c-b').querySelector('.sb-grid'), 'dragover', { dataTransfer: transfer() }).defaultPrevented, true);
});

test('a category header takes another category before or after it', async () => {
  shell.body = threeCategories;
  await open();
  assert.equal(head('c-m').getAttribute('draggable'), 'true');
  let dataTransfer = transfer();
  head('c-x').dispatch('dragstart', { dataTransfer });
  assert.ok(head('c-x').classList.contains('is-dragging'));
  assert.equal(dataTransfer.effectAllowed, 'move');
  assert.deepEqual([...dataTransfer.data.entries()], [['text/plain', '']]);
  const top = fire(head('c-m'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 });
  assert.equal(top.defaultPrevented, true);
  assert.equal(dataTransfer.dropEffect, 'move');
  assert.ok(head('c-m').classList.contains('is-drop-before'));
  head('c-m').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 400 });
  assert.ok(head('c-m').classList.contains('is-drop-after'));
  assert.ok(!head('c-m').classList.contains('is-drop-before'));
  // The middle belongs to the bottom half.
  head('c-m').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 240 });
  assert.ok(head('c-m').classList.contains('is-drop-after'));
  head('c-b').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 239 });
  assert.deepEqual(marks(), [head('c-b')], 'one mark at a time');
  assert.ok(head('c-b').classList.contains('is-drop-before'));
  head('c-x').dispatch('dragend', { dataTransfer });
  assert.ok(!head('c-x').classList.contains('is-dragging'));
  assert.equal(marks().length, 0);
  assert.notEqual(fire(head('c-m'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);

  // Bottom half of « Mèmes »: after it, so before « Bruitages ».
  dataTransfer = transfer();
  head('c-x').dispatch('dragstart', { dataTransfer });
  head('c-m').dispatch('dragover', { dataTransfer, clientX: 10, clientY: 400 });
  const drop = fire(head('c-m'), 'drop', { dataTransfer, clientX: 10, clientY: 400 });
  assert.equal(drop.defaultPrevented, true);
  assert.equal(marks().length, 0);
  await settleMany();
  assert.deepEqual(orderWrites().at(-1).body.categories, ['c-m', 'c-x', 'c-b']);
  assert.deepEqual(titles(), ['Mèmes', 'Vide', 'Bruitages', 'Sans catégorie']);

  // Top half of « Mèmes »: before it.
  dataTransfer = transfer();
  head('c-b').dispatch('dragstart', { dataTransfer });
  head('c-m').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  await settleMany();
  assert.deepEqual(orderWrites().at(-1).body.categories, ['c-b', 'c-m', 'c-x']);

  // Bottom half of the last category: the end.
  dataTransfer = transfer();
  head('c-b').dispatch('dragstart', { dataTransfer });
  head('c-x').dispatch('drop', { dataTransfer, clientX: 10, clientY: 400 });
  await settleMany();
  assert.deepEqual(orderWrites().at(-1).body.categories, ['c-m', 'c-x', 'c-b']);
  assert.equal(orderWrites().length, 3);

  // The drag ended with the drop.
  assert.notEqual(fire(head('c-m'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
});

test('a category dropped on its own place changes nothing', async () => {
  shell.body = threeCategories;
  await open();
  const dataTransfer = transfer();
  head('c-b').dispatch('dragstart', { dataTransfer });
  head('c-m').dispatch('drop', { dataTransfer, clientX: 10, clientY: 400 });
  await settleMany();
  head('c-b').dispatch('dragstart', { dataTransfer });
  head('c-b').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  await settleMany();
  assert.deepEqual(writes(), []);
});

test('a header refuses a sound, and the unsorted sounds are no category to drag', async () => {
  await open();
  assert.equal(head('').getAttribute('draggable'), null);
  head('').dispatch('dragstart', { dataTransfer: transfer() });
  assert.ok(!head('').classList.contains('is-dragging'));
  const dataTransfer = transfer();
  pad('s-boom').dispatch('dragstart', { dataTransfer });
  assert.notEqual(fire(head('c-b'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
  assert.notEqual(fire(head(''), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
  assert.equal(marks().length, 0);
  assert.notEqual(fire(head('c-b'), 'drop', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
  await settleMany();
  assert.equal(writes().length, 0);
  // The refused drop left the drag going: the pads still take it.
  assert.equal(fire(pad('s-bruh'), 'dragover', { dataTransfer, clientX: 10, clientY: 10 }).defaultPrevented, true);
});

test('the dragged sound is read from the drag data, else from the drag this window started', async () => {
  await open();
  // The drag data names the sound even when this window lost track of it.
  const started = transfer();
  pad('s-door').dispatch('dragstart', { dataTransfer: started });
  pad('s-door').dispatch('dragend', { dataTransfer: started });
  const type = [...started.data.keys()].find((name) => started.data.get(name) === 's-door');
  pad('s-boom').dispatch('drop', { dataTransfer: { getData: (name) => (name === type ? 's-door' : '') }, clientX: 10, clientY: 10 });
  await settleMany();
  assert.deepEqual(order(), ['s-door', 's-boom', 's-bruh', 's-loose']);

  // The same on the space of a section.
  section('').querySelector('.sb-grid').dispatch('drop', { dataTransfer: { getData: (name) => (name === type ? 's-boom' : '') } });
  await settleMany();
  assert.deepEqual(sectionOrder(''), ['s-loose', 's-boom']);

  // Unreadable drag data: the drag this window started names it.
  pad('s-loose').dispatch('dragstart', {});
  pad('s-door').dispatch('drop', { dataTransfer: {}, clientX: 10, clientY: 10 });
  await settleMany();
  assert.deepEqual(sectionOrder('c-m'), ['s-loose', 's-door', 's-bruh']);
});

test('a refused move is said', async () => {
  shell.routes.set('PUT /overlay/soundboard/order', httpError(400, 'order_mismatch'));
  await open();
  const dataTransfer = transfer();
  pad('s-bruh').dispatch('dragstart', { dataTransfer });
  pad('s-boom').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  await settleMany(10);
  assert.equal(harness.toastMessages().length, 1, 'the refusal is shown');
  // The order is read again from the server: the move is undone.
  assert.deepEqual(sectionOrder('c-m'), ['s-boom', 's-bruh']);
});

test('a refused move into a section or of a category is said as an error', async () => {
  shell.body = threeCategories;
  shell.routes.set('PUT /overlay/soundboard/order', httpError(503, 'unavailable'));
  await open();
  let dataTransfer = transfer();
  pad('s-boom').dispatch('dragstart', { dataTransfer });
  section('c-m').querySelector('.sb-grid').dispatch('drop', { dataTransfer });
  await settleMany(10);
  assert.deepEqual(harness.toasts().map((entry) => entry.error), [true], 'the sound move');
  harness.reset();
  shell.body = threeCategories;
  shell.routes.set('PUT /overlay/soundboard/order', httpError(503, 'unavailable'));
  await open();
  dataTransfer = transfer();
  head('c-x').dispatch('dragstart', { dataTransfer });
  head('c-m').dispatch('drop', { dataTransfer, clientX: 10, clientY: 10 });
  await settleMany(10);
  assert.deepEqual(harness.toasts().map((entry) => entry.error), [true], 'the category move');
});
