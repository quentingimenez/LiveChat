// Where a shared seek goes. A media still being received goes through its
// progressive player, which keeps the picture and what it received: the
// element never gets a new source (that blanked the picture). A ready media
// moves its own position. The real `web/overlay.js` runs here, with its
// rendering modules replaced.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { createOverlayLegacyPlaybackUtils } from '../../web/dist/renderer/overlay/legacy-playback-utils.js';

const source = readFileSync(new URL('../../web/overlay.js', import.meta.url), 'utf8');
const MEDIA_URL = 'https://api.test/overlay/media/asset-1?clientId=client-1&exp=1735689600&sig=signature';

class FakeElement {
  constructor(src) {
    this.srcHistory = [src];
    this.time = 0;
    this.timeWrites = [];
    this.paused = false;
    this.loadCalls = 0;
  }

  set src(value) {
    this.srcHistory.push(value);
  }

  get src() {
    return this.srcHistory[this.srcHistory.length - 1];
  }

  get currentTime() {
    return this.time;
  }

  set currentTime(value) {
    this.time = value;
    this.timeWrites.push(value);
  }

  load() {
    this.loadCalls += 1;
  }

  play() {
    this.paused = false;
    return Promise.resolve();
  }

  pause() {
    this.paused = true;
  }
}

function fakePlayer() {
  return {
    seeks: [],
    seek(positionSec) {
      this.seeks.push(positionSec);
    },
  };
}

// Starts overlay.js on `state` and returns its seek handler with what the
// countdown received.
function startOverlay(state) {
  const calls = [];
  let handlers = null;
  const modules = {
    __overlayLegacyRuntimeInputsUtils: { createRuntimeInputs: () => ({ nodes: {}, state, constants: {} }) },
    __overlayLegacyRuntimeMediaFrameHandlersUtils: { createRuntimeMediaFrameHandlers: () => ({}) },
    __overlayLegacyRuntimePlaybackCountdownHandlersUtils: {
      createRuntimePlaybackCountdownHandlers: () => ({
        pauseCountdown: () => calls.push('pauseCountdown'),
        resumeCountdown: () => calls.push('resumeCountdown'),
        seekCountdown: (remainingMs) => calls.push(`seekCountdown:${remainingMs}`),
        setPlaybackState: (value) => calls.push(`state:${value}`),
      }),
    },
    __overlayLegacyRuntimeRenderHandlersUtils: { createRuntimeRenderHandlers: () => ({}) },
    __overlayLegacyBootstrapUtils: {
      bootstrapOverlay: async (params) => {
        handlers = params;
      },
    },
    __overlayLegacyPlaybackUtils: createOverlayLegacyPlaybackUtils(),
    __overlayLegacyMediaOffsetUtils: {},
    __overlayCreatePlacementEditor: () => ({}),
    livechatOverlay: { onPlacement() {} },
  };
  const run = new Function('window', 'document', 'HTMLElement', source);
  run(modules, {}, class HTMLElement {});
  return { calls, onSeek: handlers.onSeek };
}

// Runs `body` with the warnings of the page collected.
function withWarnings(body) {
  const warnings = [];
  const original = console.warn;
  console.warn = (...args) => warnings.push(args);
  try {
    body();
  } finally {
    console.warn = original;
  }
  return warnings;
}

function seekPayload(positionMs) {
  return { guildId: 'guild-1', positionMs, remainingMs: 12345, paused: false };
}

test('a progressive seek goes to its player and keeps the source', () => {
  const element = new FakeElement('blob:player-1');
  const player = fakePlayer();
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: element,
    guildPaused: false,
    progressive: { url: MEDIA_URL, baseSec: 10, player },
  };
  const { calls, onSeek } = startOverlay(state);

  onSeek(seekPayload(18500));

  // The element keeps its source and its last picture: no reload.
  assert.deepEqual(element.srcHistory, ['blob:player-1'], 'a new source would blank the picture');
  assert.equal(element.loadCalls, 0);
  assert.deepEqual(player.seeks, [18.5]);
  assert.deepEqual(element.timeWrites, [], 'the player moves the position itself');
  // The countdown adopts the shared remaining time and the play resumes.
  assert.deepEqual(calls, ['seekCountdown:12345', 'resumeCountdown', 'state:playing']);
});

test('a ready media moves to the position', () => {
  const element = new FakeElement(MEDIA_URL);
  const state = { activeGuildId: 'guild-1', activePlayableElement: element, guildPaused: false, progressive: null };
  const { onSeek } = startOverlay(state);

  onSeek(seekPayload(18500));
  onSeek(seekPayload(0));

  assert.deepEqual(element.timeWrites, [18.5, 0]);
  assert.deepEqual(element.srcHistory, [MEDIA_URL]);
});

test('a position that is not one moves nothing', () => {
  const element = new FakeElement(MEDIA_URL);
  const player = fakePlayer();
  const ready = { activeGuildId: 'guild-1', activePlayableElement: element, guildPaused: false, progressive: null };
  const { calls, onSeek } = startOverlay(ready);

  onSeek(seekPayload(-1));
  onSeek(seekPayload(undefined));
  onSeek(seekPayload(Number.NaN));

  assert.deepEqual(element.timeWrites, []);
  // The shared remaining time still applies.
  assert.equal(calls.filter((call) => call === 'seekCountdown:12345').length, 3);

  const progressive = {
    activeGuildId: 'guild-1',
    activePlayableElement: element,
    guildPaused: false,
    progressive: { url: MEDIA_URL, baseSec: 0, player },
  };
  startOverlay(progressive).onSeek(seekPayload(-1));
  assert.deepEqual(player.seeks, []);
});

test('a seek without a media on screen only moves the countdown', () => {
  const player = fakePlayer();
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: null,
    guildPaused: false,
    progressive: { url: MEDIA_URL, baseSec: 0, player },
  };
  const { calls, onSeek } = startOverlay(state);

  onSeek(seekPayload(18500));

  assert.deepEqual(player.seeks, []);
  assert.deepEqual(calls, ['seekCountdown:12345', 'resumeCountdown', 'state:playing']);
});

test('a progressive stream without player stays where it is', () => {
  // Without Media Source Extensions the stream plays as a plain source: it
  // cannot seek (the browser would jump back to its start).
  const element = new FakeElement(MEDIA_URL);
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: element,
    guildPaused: false,
    progressive: { url: MEDIA_URL, baseSec: 0, player: null },
  };
  const { onSeek } = startOverlay(state);

  const warnings = withWarnings(() => onSeek(seekPayload(18500)));

  assert.deepEqual(element.timeWrites, []);
  assert.deepEqual(element.srcHistory, [MEDIA_URL]);
  assert.deepEqual(warnings, []);
});

test('a seek the media refuses is logged and the play goes on', () => {
  const failure = new Error('InvalidStateError');
  const player = {
    seek() {
      throw failure;
    },
  };
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: new FakeElement('blob:player-1'),
    guildPaused: false,
    progressive: { url: MEDIA_URL, baseSec: 0, player },
  };
  const { calls, onSeek } = startOverlay(state);

  const warnings = withWarnings(() => onSeek(seekPayload(18500)));

  assert.deepEqual(warnings, [['Overlay seek failed:', failure]]);
  assert.deepEqual(calls, ['seekCountdown:12345', 'resumeCountdown', 'state:playing']);
});

test('a seek for another job leaves the progressive media alone', () => {
  const element = new FakeElement('blob:player-1');
  const player = fakePlayer();
  const progressive = { url: MEDIA_URL, baseSec: 10, player };
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: element,
    activePlayback: { jobId: 'b' },
    guildPaused: false,
    progressive,
  };
  const { calls, onSeek } = startOverlay(state);

  onSeek({ guildId: 'guild-1', jobId: 'a', positionMs: 18500, remainingMs: 1, paused: true });

  assert.deepEqual(player.seeks, []);
  assert.equal(state.progressive, progressive);
  assert.deepEqual(element.timeWrites, []);
  assert.deepEqual(calls, []);
  assert.equal(state.guildPaused, false);
});
