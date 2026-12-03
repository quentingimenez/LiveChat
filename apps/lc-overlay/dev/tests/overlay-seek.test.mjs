// `overlay.js` is a classic script: it reads its helpers from `window` and
// registers its shared handlers during bootstrap. This test loads it in a
// `node:vm` context with small fakes to pin the progressive window branch of
// `onSeek`: a seek outside the buffered window loads a new window, adopts its
// base position and clears the pending refused-window retry.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

import { planSeek, windowUrl } from '../../web/app/core/progressive-window.js';
import { createOverlayLegacyPlaybackUtils } from '../../web/dist/renderer/overlay/legacy-playback-utils.js';

const OVERLAY_SOURCE = readFileSync(new URL('../../web/overlay.js', import.meta.url), 'utf8');
const MEDIA_URL = 'https://api.test/overlay/media/asset-1?clientId=client-1&exp=1735689600&sig=signature';

class FakeElement {
  constructor() {
    this.srcHistory = [];
    this.currentTime = 0;
    this.paused = false;
    this.loadCalls = 0;
    this.playCalls = 0;
  }

  set src(value) {
    this.srcHistory.push(value);
  }

  get src() {
    return this.srcHistory[this.srcHistory.length - 1];
  }

  get currentSrc() {
    return this.src || '';
  }

  load() {
    this.loadCalls += 1;
  }

  play() {
    this.playCalls += 1;
    return Promise.resolve();
  }

  pause() {}
}

// Load overlay.js with inert stubs for every helper it does not exercise here.
// The bootstrap stub keeps the options object, which exposes the registered
// `onSeek` and the overlays' state.
function loadOverlay(state) {
  const noop = () => {};
  const clearedTimers = [];
  const seekCountdowns = [];
  const resumed = [];
  const playbackStates = [];
  const errors = [];
  const runtime = { options: null };

  const sandbox = {
    console: {
      debug: noop,
      error: (...args) => errors.push(args),
      log: noop,
      warn: noop,
    },
    document: {},
    HTMLElement: class HTMLElement {},
    setTimeout: (callback, delayMs) => setTimeout(callback, delayMs),
  };

  Object.assign(sandbox, {
    __overlayLegacyUtils: {},
    __overlayLegacyMediaDomUtils: {},
    __overlayLegacyMediaFrameUtils: {},
    __overlayLegacyMediaFrameLayoutUtils: {},
    __overlayLegacyMediaRenderUtils: {},
    __overlayLegacyPlayFlowUtils: {},
    __overlayLegacyCountdownUtils: {},
    __overlayLegacyPlaybackUtils: createOverlayLegacyPlaybackUtils(),
    __overlayLegacyPlaybackSessionUtils: {},
    __overlayLegacyOverlayResetUtils: {},
    __overlayLegacyDiagnosticsUtils: {},
    __overlayLegacyInlineVideoUtils: {},
    __overlayLegacyTextUtils: {},
    __overlayLegacyTwitterWidgetsUtils: {},
    __overlayLegacyTweetCardPlaybackUtils: {},
    __overlayLegacyTweetCardUtils: {},
    __overlayLegacyTweetCardRendererUtils: {},
    __overlayLegacyMediaOffsetUtils: { planSeek },
    __overlayLegacyBootstrapUtils: {
      applyOverlayLayout: noop,
      bootstrapOverlay: async (options) => {
        runtime.options = options;
      },
    },
    __overlayLegacyRuntimeInputsUtils: {
      createRuntimeInputs: () => ({
        nodes: { mediaLayer: null, overlayRoot: null },
        state,
        constants: {},
      }),
    },
    __overlayLegacyRuntimeMediaFrameHandlersUtils: {
      createRuntimeMediaFrameHandlers: () => ({
        clearMediaHeaderLayoutRaf: noop,
        ensureMediaFrame: () => null,
        resetMediaFrameState: noop,
        scheduleMediaHeaderLayout: noop,
      }),
    },
    __overlayLegacyRuntimePlaybackCountdownHandlersUtils: {
      createRuntimePlaybackCountdownHandlers: () => ({
        clearCountdown: noop,
        clearOverlay: noop,
        getRemainingCountdownMs: () => null,
        pauseCountdown: noop,
        resumeCountdown: () => resumed.push(true),
        seekCountdown: (remainingMs) => seekCountdowns.push(remainingMs),
        setPlaybackState: (playbackState) => playbackStates.push(playbackState),
        startCountdown: noop,
        startPlaybackSession: noop,
      }),
    },
    __overlayLegacyRuntimeRenderHandlersUtils: {
      createRuntimeRenderHandlers: () => ({
        ensureTwitterWidgets: noop,
        onPlay: async () => {},
        onSettings: noop,
        relayoutActiveMedia: () => false,
      }),
    },
    __overlayCreatePlacementEditor: () => ({
      start: noop,
      stop: noop,
      syncLayout: noop,
    }),
    livechatOverlay: {
      finishPlacement: noop,
      getConfig: async () => ({}),
      onPause: noop,
      onPlacement: noop,
      onPlay: noop,
      onSeek: noop,
      onSettings: noop,
      onStop: noop,
      rendererReady: noop,
      reportError: noop,
      reportPlaybackState: noop,
      reportPlaybackStop: noop,
      requestGuildPause: noop,
    },
    clearTimeout: (timeoutId) => clearedTimers.push(timeoutId),
  });

  const context = vm.createContext(sandbox);
  sandbox.window = sandbox;
  vm.runInContext(OVERLAY_SOURCE, context, { filename: 'overlay.js' });

  assert.ok(runtime.options, 'overlay.js bootstrapped');
  return { ...runtime.options, errors, clearedTimers, seekCountdowns, resumed, playbackStates };
}

test('onSeek_loads_a_progressive_window_and_clears_the_pending_retry', async () => {
  const element = new FakeElement();
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: element,
    guildPaused: false,
    progressive: { url: MEDIA_URL, baseSec: 10, attempt: 3, targetSec: 10, retryTimer: 77 },
  };
  const previousProgressive = state.progressive;

  const overlay = loadOverlay(state);
  await Promise.resolve();
  assert.deepEqual(overlay.errors, []);

  overlay.onSeek({ guildId: 'guild-1', positionMs: 18500, remainingMs: 12345, paused: false });

  // The stream has no byte ranges: the position is reached by loading a new
  // window that begins there.
  assert.equal(element.src, windowUrl(MEDIA_URL, 1850));
  assert.equal(element.loadCalls, 1);
  assert.deepEqual({ ...state.progressive }, {
    url: MEDIA_URL,
    baseSec: 18.5,
    attempt: 0,
    targetSec: 18.5,
  });
  // The window change supersedes the refused-window retry that was waiting.
  assert.deepEqual(overlay.clearedTimers, [77]);
  assert.equal(previousProgressive.retryTimer, null);
  // The countdown adopts the shared remaining time and the play resumes.
  assert.deepEqual(overlay.seekCountdowns, [12345]);
  assert.equal(overlay.resumed.length, 1);
  assert.deepEqual(overlay.playbackStates, ['playing']);
});

test('onSeek_for_another_job_leaves_the_progressive_media_alone', async () => {
  const element = new FakeElement();
  const progressive = { url: MEDIA_URL, baseSec: 10, attempt: 3, targetSec: 10, retryTimer: 77 };
  const state = {
    activeGuildId: 'guild-1',
    activePlayableElement: element,
    activePlayback: { jobId: 'b' },
    guildPaused: false,
    progressive,
  };
  const before = { ...progressive };
  const { src } = element;

  const overlay = loadOverlay(state);
  await Promise.resolve();
  overlay.onSeek({ guildId: 'guild-1', jobId: 'a', positionMs: 18500, remainingMs: 1, paused: true });

  // The window being loaded again keeps its pending retry.
  assert.equal(element.src, src);
  assert.equal(element.loadCalls, 0);
  assert.equal(state.progressive, progressive);
  assert.deepEqual(progressive, before);
  assert.deepEqual(overlay.clearedTimers, []);
  assert.deepEqual(overlay.seekCountdowns, []);
  assert.equal(state.guildPaused, false);
});
