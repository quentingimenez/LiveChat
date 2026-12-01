// A live has no end of its own: the overlay shows no countdown, never clears
// itself when the stream breaks (it reconnects to the relay), and leaves the
// screen only on the server's stop.

import assert from 'node:assert/strict';
import test from 'node:test';

import { createOverlayLegacyMediaRenderUtils } from '../../web/dist/renderer/overlay/legacy-media-render-utils.js';
import { createOverlayLegacyPlayFlowUtils } from '../../web/dist/renderer/overlay/legacy-play-flow-utils.js';

const { renderMedia } = createOverlayLegacyMediaRenderUtils();
const { runPlayFlow } = createOverlayLegacyPlayFlowUtils();

class FakeElement {
  constructor() {
    this.listeners = {};
    this.playCalls = 0;
    this.loadCalls = 0;
    this.srcHistory = [];
    this.paused = false;
    this.ended = false;
  }
  set src(value) {
    this.srcHistory.push(value);
  }
  get src() {
    return this.srcHistory[this.srcHistory.length - 1];
  }
  addEventListener(name, handler) {
    (this.listeners[name] ||= []).push(handler);
  }
  dispatch(name) {
    for (const handler of this.listeners[name] || []) {
      handler();
    }
  }
  load() {
    this.loadCalls += 1;
  }
  play() {
    this.playCalls += 1;
    return Promise.resolve();
  }
}
globalThis.HTMLElement = FakeElement;

const LIVE_URL = 'https://api.test/overlay/live/job-1?clientId=c&exp=9&sig=ab';
const live = { kind: 'live', url: LIVE_URL, durationSec: 43200, durationCs: 4320000 };

async function play(payload) {
  const element = new FakeElement();
  const calls = [];
  const timers = [];
  const state = {};
  await renderMedia({
    payload,
    state,
    buildAuthorizedMediaUrl: (url) => url,
    setActiveObjectUrl: () => {},
    createMediaElement: () => element,
    attachMediaDiagnostics: () => {},
    ensureMediaFrame: () => new FakeElement(),
    mediaLayer: new FakeElement(),
    attachMediaElement: () => true,
    scheduleMediaHeaderLayout: () => {},
    applyVolume: () => {},
    setActivePlayableElement: (next) => {
      state.activePlayableElement = next;
    },
    applyMediaStartOffset: (_element, offset) => calls.push(['offset', offset]),
    resolveStartOffsetSec: () => 12,
    resumeCountdown: () => calls.push('resumeCountdown'),
    pauseCountdown: () => calls.push('pauseCountdown'),
    setPlaybackState: (value) => calls.push(['state', value]),
    clearOverlay: () => calls.push('clearOverlay'),
    logAutoplayError: () => {},
    requestGuildPause: (paused) => calls.push(['requestGuildPause', paused]),
    setTimeout: (callback, delayMs) => {
      timers.push({ callback, delayMs });
      return timers.length;
    },
  });
  return { element, calls, timers, state };
}

test('a live plays from where the stream is, never from an offset', async () => {
  const { element, calls } = await play({ jobId: 'job-1', media: live });
  assert.equal(element.src, LIVE_URL);
  assert.equal(element.playCalls, 1);
  assert.equal(calls.some((call) => Array.isArray(call) && call[0] === 'offset'), false);
});

test('a broken live stream reconnects instead of clearing the overlay', async () => {
  const { element, calls, timers } = await play({ jobId: 'job-1', media: live });
  element.ended = true;
  element.dispatch('ended');
  assert.equal(calls.includes('clearOverlay'), false);
  assert.equal(timers.length, 1, 'one reconnection is scheduled');
  timers[0].callback();
  assert.equal(element.src, LIVE_URL);
  assert.equal(element.loadCalls, 1);
  assert.equal(element.playCalls, 2);

  // An error (relay restarting) reconnects the same way.
  element.dispatch('error');
  assert.equal(timers.length, 2);
  timers[1].callback();
  assert.equal(element.playCalls, 3);
});

test('a stopped live does not reconnect', async () => {
  const { element, timers, state } = await play({ jobId: 'job-1', media: live });
  state.activePlayableElement = null;
  element.dispatch('ended');
  assert.equal(timers.length, 0, 'a stopped live schedules no reconnection');
  // Stopped while a reconnection was already waiting: it does nothing.
  state.activePlayableElement = element;
  element.dispatch('error');
  state.activePlayableElement = null;
  for (const timer of timers) {
    timer.callback();
  }
  assert.equal(element.playCalls, 1);
});

test('a live paused by the browser does not pause the guild', async () => {
  const { element, calls } = await play({ jobId: 'job-1', media: live });
  element.dispatch('pause');
  assert.equal(calls.some((call) => Array.isArray(call) && call[0] === 'requestGuildPause'), false);
});

test('a video still clears at its own end', async () => {
  const { element, calls, timers } = await play({
    jobId: 'job-2',
    media: { kind: 'video', url: 'https://media.test/clip', durationSec: 3 },
  });
  element.dispatch('ended');
  assert.deepEqual(calls.filter((call) => call === 'clearOverlay'), ['clearOverlay']);
  assert.equal(timers.length, 0);
});

test('a live shows no countdown and never clears on a timer', async () => {
  const calls = [];
  const record = (name) => (...args) => calls.push([name, ...args]);
  await runPlayFlow({
    payload: { jobId: 'job-1', durationSec: 43200, durationCs: 4320000, media: live },
    clearOverlay: record('clearOverlay'),
    startPlaybackSession: record('startPlaybackSession'),
    applyOverlayInfo: record('applyOverlayInfo'),
    renderTweetCard: () => false,
    renderMedia: async () => {},
    applyMediaHeaderAuthor: record('applyMediaHeaderAuthor'),
    applyMediaFooterText: record('applyMediaFooterText'),
    logRenderError: record('logRenderError'),
    reportError: record('reportError'),
    startCountdown: record('startCountdown'),
    pauseCountdown: record('pauseCountdown'),
    setResetTimer: record('setResetTimer'),
    setTimeout: (callback, delayMs) => {
      calls.push(['setTimeout', delayMs]);
      return 1;
    },
    clearCountdown: record('clearCountdown'),
  });
  const names = calls.map(([name]) => name);
  assert.equal(names.includes('startCountdown'), false);
  assert.equal(names.includes('setTimeout'), false);
  assert.ok(names.includes('clearCountdown'));
});
