// Closing the board only hides its window: its page kept running, with every
// picture it had decoded, for as long as the overlay ran. The page now asks the
// shell to unload it once it has stayed hidden for a while and holds nothing
// the user would lose. These tests pin when it asks (hidden long enough, also
// for a board created hidden at startup), when it waits (shown again, a dialog,
// unsaved settings, a preview still playing, an unfinished upload, a refusal
// of the shell) and the non-regression case: a board on screen is never
// unloaded.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import {
  initPageRelease,
  mediaPlaying,
  pageHoldsWork,
  RELEASE_AFTER_HIDDEN_MS,
  RELEASE_RETRY_MS,
} from '../../web/app/core/page-release.js';

function createClock() {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  return {
    setTimeout(callback, delay) {
      const id = nextId;
      nextId += 1;
      timers.set(id, { at: now + delay, callback });
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
    pending: () => timers.size,
    // Runs the timers due within `ms`, in order, then lets their promises settle.
    async advance(ms) {
      const end = now + ms;
      for (;;) {
        const due = [...timers.entries()].filter(([, timer]) => timer.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
        if (!due) {
          break;
        }
        timers.delete(due[0]);
        now = due[1].at;
        due[1].callback();
        await new Promise((resolve) => setImmediate(resolve));
      }
      now = end;
    },
  };
}

function fakeDocument(hidden) {
  const listeners = new Set();
  return {
    hidden,
    addEventListener(type, listener) {
      assert.equal(type, 'visibilitychange');
      listeners.add(listener);
    },
    removeEventListener(type, listener) {
      listeners.delete(listener);
    },
    setHidden(value) {
      this.hidden = value;
      for (const listener of listeners) {
        listener();
      }
    },
  };
}

function setup({ hidden = false, holds = () => false, answer = () => true } = {}) {
  const clock = createClock();
  const doc = fakeDocument(hidden);
  const calls = [];
  const control = initPageRelease({
    doc,
    timers: clock,
    holdsWork: holds,
    release: async () => {
      calls.push(clock);
      return answer(calls.length);
    },
  });
  return { clock, doc, calls, control };
}

test('a board hidden long enough asks to be unloaded, once', async () => {
  const { clock, doc, calls } = setup();
  doc.setHidden(true);
  await clock.advance(RELEASE_AFTER_HIDDEN_MS - 1);
  assert.equal(calls.length, 0, 'not before the delay');
  await clock.advance(1);
  assert.equal(calls.length, 1);
  await clock.advance(10 * RELEASE_AFTER_HIDDEN_MS);
  assert.equal(calls.length, 1, 'an unloaded page asks nothing more');
});

test('a board created hidden at startup counts as hidden', async () => {
  const { clock, calls } = setup({ hidden: true });
  await clock.advance(RELEASE_AFTER_HIDDEN_MS);
  assert.equal(calls.length, 1);
});

test('a board shown again before the delay stays loaded', async () => {
  const { clock, doc, calls } = setup();
  doc.setHidden(true);
  await clock.advance(RELEASE_AFTER_HIDDEN_MS / 2);
  doc.setHidden(false);
  await clock.advance(10 * RELEASE_AFTER_HIDDEN_MS);
  assert.equal(calls.length, 0);
  assert.equal(clock.pending(), 0);
  // Hidden again: the delay starts over.
  doc.setHidden(true);
  await clock.advance(RELEASE_AFTER_HIDDEN_MS - 1);
  assert.equal(calls.length, 0);
  await clock.advance(1);
  assert.equal(calls.length, 1);
});

test('a board on screen is never unloaded', async () => {
  const { clock, calls } = setup({ hidden: false });
  await clock.advance(100 * RELEASE_AFTER_HIDDEN_MS);
  assert.equal(calls.length, 0);
  assert.equal(clock.pending(), 0);
});

test('a page holding work waits until the work is gone', async () => {
  let holding = true;
  const { clock, doc, calls } = setup({ holds: () => holding });
  doc.setHidden(true);
  await clock.advance(RELEASE_AFTER_HIDDEN_MS + 5 * RELEASE_RETRY_MS);
  assert.equal(calls.length, 0);
  holding = false;
  await clock.advance(RELEASE_RETRY_MS);
  assert.equal(calls.length, 1);
});

test('a refusal of the shell is tried again while the board stays hidden', async () => {
  const { clock, doc, calls } = setup({ answer: (count) => count >= 3 });
  doc.setHidden(true);
  await clock.advance(RELEASE_AFTER_HIDDEN_MS);
  assert.equal(calls.length, 1);
  await clock.advance(RELEASE_RETRY_MS);
  assert.equal(calls.length, 2);
  await clock.advance(RELEASE_RETRY_MS);
  assert.equal(calls.length, 3);
  await clock.advance(10 * RELEASE_RETRY_MS);
  assert.equal(calls.length, 3, 'accepted: no more tries');
});

test('a failed call to the shell is tried again too', async () => {
  const { clock, doc, calls } = setup({
    answer: (count) => {
      if (count === 1) {
        throw new Error('ipc down');
      }
      return true;
    },
  });
  doc.setHidden(true);
  await clock.advance(RELEASE_AFTER_HIDDEN_MS + RELEASE_RETRY_MS);
  assert.equal(calls.length, 2);
});

test('dispose stops the timer and the listener', async () => {
  const { clock, doc, calls, control } = setup();
  doc.setHidden(true);
  control.dispose();
  await clock.advance(10 * RELEASE_AFTER_HIDDEN_MS);
  doc.setHidden(false);
  doc.setHidden(true);
  await clock.advance(10 * RELEASE_AFTER_HIDDEN_MS);
  assert.equal(calls.length, 0);
});

test('pageHoldsWork: a dialog, unsaved settings, a playing preview or an unfinished upload hold the page', () => {
  const idle = { dialogOpen: false, settingsDirty: false, mediaPlaying: false, uploads: [] };
  assert.equal(pageHoldsWork(idle), false);
  assert.equal(pageHoldsWork({}), false, 'nothing known: nothing held');
  assert.equal(pageHoldsWork({ ...idle, dialogOpen: true }), true);
  assert.equal(pageHoldsWork({ ...idle, settingsDirty: true }), true);
  assert.equal(pageHoldsWork({ ...idle, mediaPlaying: true }), true);
  for (const status of ['waiting', 'sending', 'failed']) {
    assert.equal(pageHoldsWork({ ...idle, uploads: [{ status }] }), true, status);
    assert.equal(pageHoldsWork({ ...idle, uploads: [{ status, cancelled: true }] }), false, `${status} cancelled`);
  }
  // The server finishes a conversion on its own: the reloaded board shows it.
  for (const status of ['converting', 'done']) {
    assert.equal(pageHoldsWork({ ...idle, uploads: [{ status }] }), false, status);
  }
});

test('mediaPlaying: only an audio or video element that plays counts', () => {
  const page = (...media) => ({
    querySelectorAll(selector) {
      assert.equal(selector, 'audio, video');
      return media;
    },
  });
  assert.equal(mediaPlaying(page()), false);
  // Card thumbnails are paused videos; a finished preview has ended.
  assert.equal(mediaPlaying(page({ paused: true, ended: false }, { paused: false, ended: true })), false);
  assert.equal(mediaPlaying(page({ paused: true, ended: false }, { paused: false, ended: false })), true);
});
