// A shared pause belongs to one job. Once another job is on air, the on-air bar
// must neither show it paused nor move it to the position of the paused job.

import test, { after, beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const env = installFakeEditorDom();
after(() => env.restore());

const scaleOf = (fill) => {
  const written = fill.style.transform || fill.getAttribute('style') || '';
  const match = /scaleX\(([^)]+)\)/.exec(written);
  return match ? Number(match[1]) : null;
};
globalThis.getComputedStyle = (node) => ({
  transform: scaleOf(node) === null ? 'none' : `matrix(${scaleOf(node)}, 0, 0, 1, 0, 0)`,
});
globalThis.requestAnimationFrame = () => 0;

// The views listen on the document: run their real listeners.
const listeners = new Map();
document.addEventListener = (type, listener) => {
  listeners.set(type, [...(listeners.get(type) || []), listener]);
};
document.dispatchEvent = (event) => {
  for (const listener of listeners.get(event.type) || []) {
    listener(event);
  }
  return true;
};

// Each read of the queue waits for the test to answer it.
let reads = [];
window.__TAURI_INTERNALS__ = {
  invoke: (command) =>
    command === 'guild_api'
      ? new Promise((resolve) => reads.push((body) => resolve({ ok: true, status: 200, body })))
      : Promise.resolve({}),
  transformCallback: () => 1,
};
const settle = () => new Promise((resolve) => setImmediate(resolve));

const { state } = await import('../../web/app/core/state.js');
const { loadQueue } = await import('../../web/app/data.js');
const { renderOnAir } = await import('../../web/app/views/queue.js');

const NOW = Date.parse('2026-12-03T20:00:00.000Z');
const job = (id, durationSec, elapsedSec) => ({
  id,
  title: id,
  durationSec,
  startedAt: new Date(NOW - elapsedSec * 1000).toISOString(),
});
const jobA = () => job('a', 30, 20);
const jobB = () => job('b', 40, 0);
const guild = (guildId) => ({ membership: { guildId, muted: false }, connection: {} });

let g1;
let g2;

beforeEach((t) => {
  env.reset();
  const bar = document.createElement('footer');
  bar.id = 'onair';
  bar.hidden = true;
  const header = document.createElement('header');
  header.id = 'header';
  document.body.append(bar, header);
  t.mock.method(Date, 'now', () => NOW);
  reads = [];
  // Reads of the queue are skipped while hidden: most tests bring their own data.
  document.hidden = true;
  g1 = guild('g1');
  g2 = guild('g2');
  state.info = { permissions: { stop: true } };
  state.guilds = [g1, g2];
  // The settings page: only the on-air bar is painted.
  state.page = 'settings';
  state.activeGuildId = null;
  state.queue = { playing: null, pending: [], at: NOW };
  guildsUpdated();
  state.activeGuildId = 'g1';
  guildsUpdated();
});

const fill = () => document.querySelector('[data-onair-progress]');
const pausedBadge = () => Boolean(document.querySelector('.badge'));
const startOffset = () => (NOW - Date.parse(state.queue.playing.startedAt)) / 1000;

function guildsUpdated() {
  document.dispatchEvent(new CustomEvent('livechat:guilds-updated'));
}

// What `loadQueueForGuild` does once the server answered.
function queueRead(playing) {
  state.queue.playing = playing;
  document.dispatchEvent(new CustomEvent('livechat:queue'));
  renderOnAir();
}

function pause(target, jobId, remainingMs) {
  target.connection = { paused: true, pausedJobId: jobId, pausedRemainingMs: remainingMs };
}

function lift(target) {
  target.connection = { paused: false, pausedJobId: null, pausedRemainingMs: null };
}

function pauseJobA() {
  queueRead(jobA());
  pause(g1, 'a', 10_000);
  guildsUpdated();
  assert.equal(pausedBadge(), true);
  assert.equal(scaleOf(fill()), 20 / 30);
}

test('le média suivant n’hérite pas de la pause du média arrêté', () => {
  pauseJobA();
  // The queue may be read before the overlay publishes the lifted pause.
  queueRead(jobB());
  assert.equal(pausedBadge(), false);
  assert.equal(scaleOf(fill()), 0);
  lift(g1);
  guildsUpdated();
  assert.equal(pausedBadge(), false);
  assert.equal(scaleOf(fill()), 0);
  assert.equal(startOffset(), 0);
});

test('une pause sans média connu s’applique au média à l’antenne', () => {
  queueRead(jobA());
  pause(g1, null, 10_000);
  guildsUpdated();
  assert.equal(pausedBadge(), true);
  assert.equal(scaleOf(fill()), 20 / 30);
});

test('la reprise du média en pause repart de la position gelée', () => {
  pauseJobA();
  state.queue.playing = job('a', 30, 25);
  lift(g1);
  guildsUpdated();
  assert.equal(pausedBadge(), false);
  assert.equal(startOffset(), 20);
});

test('la pause annoncée avant la lecture de la file est reprise à la bonne place', () => {
  queueRead(jobA());
  // Job B already plays and is paused at 5 s, but the board still shows A.
  pause(g1, 'b', 35_000);
  guildsUpdated();
  assert.equal(pausedBadge(), false);
  queueRead(job('b', 40, 8));
  assert.equal(pausedBadge(), true);
  assert.equal(scaleOf(fill()), 5 / 40);
  lift(g1);
  guildsUpdated();
  assert.equal(startOffset(), 5);
});

test('le changement de guilde ne reprend pas un média à la position d’un autre', () => {
  pauseJobA();
  // The new guild is known before its queue: the bar still holds job A.
  pause(g2, 'b', 35_000);
  state.activeGuildId = 'g2';
  guildsUpdated();
  queueRead(job('b', 40, 8));
  lift(g2);
  guildsUpdated();
  assert.equal(startOffset(), 5);
});

test('quitter une guilde en pause n’est pas une reprise de son média', () => {
  pauseJobA();
  state.queue.playing = job('a', 30, 25);
  state.activeGuildId = 'g2';
  guildsUpdated();
  assert.equal(startOffset(), 25);
});

test('la levée de pause reçue avant la file ne déplace pas le média suivant', () => {
  pauseJobA();
  lift(g1);
  guildsUpdated();
  queueRead(jobB());
  assert.equal(pausedBadge(), false);
  assert.equal(scaleOf(fill()), 0);
  assert.equal(startOffset(), 0);
});

// The lifted pause of a stopped job looks like a resume: its background read
// supersedes the one in flight, and the hint joins that dropped read.
async function stopPausedJobA(answer) {
  pauseJobA();
  document.hidden = false;
  loadQueue();
  lift(g1);
  guildsUpdated();
  loadQueue();
  await settle();
  assert.equal(reads.length, 2);
  for (const read of reads) {
    read(answer);
  }
  await settle();
  await settle();
}

test('la barre se cache quand le média en pause est arrêté', async () => {
  await stopPausedJobA({ playing: null, pending: [] });
  assert.equal(state.queue.playing, null);
  assert.equal(document.getElementById('onair').hidden, true);
});

test('la board passe au média suivant quand le média en pause est arrêté', async () => {
  // On the settings page, painting the header empties it.
  const header = document.getElementById('header');
  header.append(document.createElement('span'));
  await stopPausedJobA({ playing: jobB(), pending: [] });
  assert.equal(header.children.length, 0);
  assert.equal(document.querySelector('.title').textContent, 'b');
  assert.equal(scaleOf(fill()), 0);
});

test('la lecture de fond d’une reprise ne repeint pas le même média', async () => {
  pauseJobA();
  document.hidden = false;
  lift(g1);
  guildsUpdated();
  const painted = fill();
  await settle();
  assert.equal(reads.length, 1);
  reads[0]({ playing: jobA(), pending: [] });
  await settle();
  await settle();
  assert.equal(fill(), painted);
});

test('une lecture ordinaire de la file repeint le même média', async () => {
  queueRead(jobA());
  const painted = fill();
  document.hidden = false;
  loadQueue();
  await settle();
  reads[0]({ playing: jobA(), pending: [] });
  await settle();
  await settle();
  assert.notEqual(fill(), painted);
});
