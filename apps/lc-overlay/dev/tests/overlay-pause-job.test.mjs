// A shared pause, resume or seek names the job it was asked for. The overlay
// may receive it once another job is on screen: it must then leave it alone.
// The real `web/overlay.js` runs here, with its rendering modules replaced.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { planSeek } from '../../web/app/core/progressive-window.js';
import { createOverlayLegacyPlaybackUtils } from '../../web/dist/renderer/overlay/legacy-playback-utils.js';

const source = readFileSync(new URL('../../web/overlay.js', import.meta.url), 'utf8');

function mediaElement() {
  return {
    paused: false,
    currentTime: 3,
    pause() {
      this.paused = true;
    },
    play() {
      this.paused = false;
      return Promise.resolve();
    },
  };
}

// Starts overlay.js and returns its handlers with the state they act on.
function startOverlay() {
  const state = { activeGuildId: 'g1', activePlayback: null, activePlayableElement: null, guildPaused: false };
  const calls = [];
  const record = (name) => (value) => calls.push(value === undefined ? name : `${name}:${value}`);
  let handlers = null;
  const modules = {
    __overlayLegacyRuntimeInputsUtils: { createRuntimeInputs: () => ({ nodes: {}, state, constants: {} }) },
    __overlayLegacyRuntimeMediaFrameHandlersUtils: { createRuntimeMediaFrameHandlers: () => ({}) },
    __overlayLegacyRuntimePlaybackCountdownHandlersUtils: {
      createRuntimePlaybackCountdownHandlers: () => ({
        pauseCountdown: record('pauseCountdown'),
        resumeCountdown: record('resumeCountdown'),
        seekCountdown: record('seekCountdown'),
        setPlaybackState: record('state'),
      }),
    },
    __overlayLegacyRuntimeRenderHandlersUtils: { createRuntimeRenderHandlers: () => ({}) },
    __overlayLegacyBootstrapUtils: {
      bootstrapOverlay: async (params) => {
        handlers = params;
      },
    },
    __overlayLegacyPlaybackUtils: createOverlayLegacyPlaybackUtils(),
    __overlayLegacyMediaOffsetUtils: { planSeek },
    __overlayCreatePlacementEditor: () => ({}),
    livechatOverlay: { onPlacement() {} },
  };
  const run = new Function('window', 'document', 'HTMLElement', source);
  run(modules, {}, class HTMLElement {});
  return { state, calls, onPause: handlers.onPause, onSeek: handlers.onSeek };
}

function playing(jobId) {
  const overlay = startOverlay();
  overlay.state.activePlayback = { jobId };
  overlay.state.activePlayableElement = mediaElement();
  overlay.element = overlay.state.activePlayableElement;
  return overlay;
}

test('la pause d’un autre média ne fige pas le média à l’écran', () => {
  const overlay = playing('b');
  overlay.onPause({ paused: true, jobId: 'a', remainingMs: 8000, guildId: 'g1' });
  assert.equal(overlay.element.paused, false);
  assert.equal(overlay.state.guildPaused, false);
  assert.deepEqual(overlay.calls, []);
});

test('la pause du média à l’écran le fige', () => {
  const overlay = playing('b');
  overlay.onPause({ paused: true, jobId: 'b', remainingMs: 8000, guildId: 'g1' });
  assert.equal(overlay.element.paused, true);
  assert.equal(overlay.state.guildPaused, true);
  assert.deepEqual(overlay.calls, ['pauseCountdown', 'state:paused']);
});

test('la reprise d’un autre média ne relance pas le média à l’écran', () => {
  const overlay = playing('b');
  overlay.onPause({ paused: true, jobId: 'b', guildId: 'g1' });
  overlay.calls.length = 0;
  overlay.onPause({ paused: false, jobId: 'a', guildId: 'g1' });
  assert.equal(overlay.element.paused, true);
  assert.equal(overlay.state.guildPaused, true);
  assert.deepEqual(overlay.calls, []);
});

test('une reprise sans média nommé relance le média à l’écran', () => {
  const overlay = playing('b');
  overlay.onPause({ paused: true, jobId: 'b', guildId: 'g1' });
  overlay.onPause({ paused: false, guildId: 'g1' });
  assert.equal(overlay.element.paused, false);
  assert.equal(overlay.state.guildPaused, false);
});

test('le déplacement d’un autre média ne touche pas le média à l’écran', () => {
  const overlay = playing('b');
  overlay.onSeek({ jobId: 'a', positionMs: 9000, remainingMs: 1000, paused: true, guildId: 'g1' });
  assert.equal(overlay.element.currentTime, 3);
  assert.equal(overlay.element.paused, false);
  assert.equal(overlay.state.guildPaused, false);
  assert.deepEqual(overlay.calls, []);
});

test('le déplacement du média à l’écran est appliqué', () => {
  const overlay = playing('b');
  overlay.onSeek({ jobId: 'b', positionMs: 9000, remainingMs: 1000, paused: true, guildId: 'g1' });
  assert.equal(overlay.element.currentTime, 9);
  assert.equal(overlay.element.paused, true);
  assert.deepEqual(overlay.calls, ['seekCountdown:1000', 'pauseCountdown', 'state:paused']);
});

test('sans média à l’écran, la pause d’un média nommé est ignorée', () => {
  const overlay = startOverlay();
  overlay.onPause({ paused: true, jobId: 'a', guildId: 'g1' });
  assert.equal(overlay.state.guildPaused, false);
});

test('une pause d’une autre guilde reste ignorée', () => {
  const overlay = playing('b');
  overlay.onPause({ paused: true, jobId: 'b', guildId: 'g2' });
  assert.equal(overlay.element.paused, false);
});

test('un identifiant vide ne nomme aucun média, les espaces autour ne comptent pas', () => {
  for (const jobId of ['', '  ', ' b ']) {
    const overlay = playing('b');
    overlay.onPause({ paused: true, jobId, guildId: 'g1' });
    assert.equal(overlay.element.paused, true, `jobId ${JSON.stringify(jobId)}`);
  }
});

test('sans média à l’écran, le déplacement d’un média nommé est ignoré', () => {
  const overlay = startOverlay();
  overlay.onSeek({ jobId: 'a', positionMs: 1000, remainingMs: 9000, paused: true, guildId: 'g1' });
  assert.equal(overlay.state.guildPaused, false);
  assert.deepEqual(overlay.calls, []);
});
