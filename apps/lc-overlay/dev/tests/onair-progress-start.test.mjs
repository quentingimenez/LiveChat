// The on-air progress bar of a media that just started must appear at the
// media's own position (0 %), not at the one the previous media ended on.

import test, { after, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const env = installFakeEditorDom();
after(() => env.restore());

// Like a browser, the computed transform follows the last value written on the
// fill: its initial style attribute, then `style.transform`.
const scaleOf = (fill) => {
  const written = fill.style.transform || fill.getAttribute('style') || '';
  const match = /scaleX\(([^)]+)\)/.exec(written);
  return match ? Number(match[1]) : null;
};
globalThis.getComputedStyle = (node) => ({
  transform: scaleOf(node) === null ? 'none' : `matrix(${scaleOf(node)}, 0, 0, 1, 0, 0)`,
});

// Frames are run by hand: the first paint and the next frame are both checked.
let frames = [];
globalThis.requestAnimationFrame = (callback) => frames.push(callback);
const nextFrame = () => {
  const pending = frames;
  frames = [];
  for (const callback of pending) {
    callback();
  }
};

const { state } = await import('../../web/app/core/state.js');
const { renderOnAir, tickQueueClock } = await import('../../web/app/views/queue.js');

const NOW = Date.parse('2026-12-03T20:00:00.000Z');
const DURATION_SEC = 30;
const job = (id, elapsedSec) => ({
  id,
  title: id,
  durationSec: DURATION_SEC,
  startedAt: new Date(NOW - elapsedSec * 1000).toISOString(),
});

let guild;

beforeEach((t) => {
  env.reset();
  frames = [];
  const bar = document.createElement('footer');
  bar.id = 'onair';
  bar.hidden = true;
  document.body.append(bar);
  t.mock.method(Date, 'now', () => NOW);
  guild = { membership: { guildId: 'g1', muted: false }, connection: {} };
  state.info = { permissions: { stop: true } };
  state.guilds = [guild];
  state.activeGuildId = 'g1';
  state.queue = { playing: null, pending: [], at: NOW };
  renderOnAir();
});

const bar = () => document.getElementById('onair');
const fill = () => document.querySelector('[data-onair-progress]');

function show(playing) {
  state.queue.playing = playing;
  renderOnAir();
}

test('un média lancé après la fin du précédent apparaît à 0 %', () => {
  show(job('a', DURATION_SEC));
  assert.equal(scaleOf(fill()), 1);
  show(null);
  assert.equal(bar().hidden, true);
  show(job('b', 0));
  assert.equal(bar().hidden, false);
  assert.equal(scaleOf(fill()), 0);
});

test('un média qui enchaîne directement sur le précédent apparaît à 0 %', () => {
  show(job('a', DURATION_SEC));
  show(job('b', 0));
  assert.equal(scaleOf(fill()), 0);
});

test('un média rejoint en cours de route apparaît à sa position réelle', () => {
  show(job('a', DURATION_SEC));
  show(job('b', 12));
  assert.equal(scaleOf(fill()), 12 / DURATION_SEC);
});

test('un nouveau rendu du même média garde la position visible', () => {
  show(job('a', 0));
  const before = fill();
  before.style.transform = 'scaleX(0.4)';
  show(job('a', 15));
  assert.notEqual(fill(), before);
  assert.equal(scaleOf(fill()), 0.4);
  nextFrame();
  assert.equal(scaleOf(fill()), 0.5);
});

test('le même média réaffiché après avoir été caché repart de sa position réelle', () => {
  show(job('a', 3));
  guild.membership.muted = true;
  renderOnAir();
  assert.equal(bar().hidden, true);
  guild.membership.muted = false;
  show(job('a', 15));
  assert.equal(scaleOf(fill()), 0.5);
});

// The queue tab stores the new job, then reads the history before painting the
// bar: the fast tick must not slide the previous media's fill back to 0 %.
test('le tic ne fait pas reculer la barre du média précédent', () => {
  show(job('a', DURATION_SEC));
  const previous = fill();
  state.queue.playing = job('b', 0);
  tickQueueClock(NOW);
  assert.equal(scaleOf(previous), 1);
  assert.notEqual(fill(), previous);
  assert.equal(scaleOf(fill()), 0);
  assert.equal(document.querySelector('.title').textContent, 'b');
});

test('le tic suit le même média sans reconstruire la barre', () => {
  show(job('a', 0));
  const before = fill();
  tickQueueClock(NOW + 15_000);
  assert.equal(fill(), before);
  assert.equal(scaleOf(before), 0.5);
});

test('le tic ne réaffiche pas une barre cachée', () => {
  show(job('a', 3));
  show(null);
  state.queue.playing = job('b', 0);
  tickQueueClock(NOW);
  assert.equal(bar().hidden, true);
});
