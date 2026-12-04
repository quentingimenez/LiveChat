// A stop names the media it was asked for. An overlay showing another media
// (it is one media late, or already on the next one) must keep it: only the
// named media leaves the screen. The real `web/overlay.js` runs here, with its
// rendering modules replaced.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { planSeek } from '../../web/app/core/progressive-window.js';
import { createOverlayLegacyPlaybackUtils } from '../../web/dist/renderer/overlay/legacy-playback-utils.js';

const source = readFileSync(new URL('../../web/overlay.js', import.meta.url), 'utf8');

// Starts overlay.js and returns its stop handler with the state it reads.
function startOverlay() {
  const state = { activeGuildId: null, activePlayback: null, activePlayableElement: null, guildPaused: false };
  const cleared = [];
  let handlers = null;
  const modules = {
    __overlayLegacyRuntimeInputsUtils: { createRuntimeInputs: () => ({ nodes: {}, state, constants: {} }) },
    __overlayLegacyRuntimeMediaFrameHandlersUtils: { createRuntimeMediaFrameHandlers: () => ({}) },
    __overlayLegacyRuntimePlaybackCountdownHandlersUtils: {
      createRuntimePlaybackCountdownHandlers: () => ({
        clearOverlay: (options) => {
          cleared.push(options && typeof options.reason === 'string' ? options.reason : 'ended');
          state.activePlayback = null;
        },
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
  return { state, cleared, onStop: handlers.onStop };
}

// An overlay showing `jobId` of `guildId`.
function showing(jobId, guildId = 'g1') {
  const overlay = startOverlay();
  overlay.state.activePlayback = { jobId };
  overlay.state.activeGuildId = guildId;
  return overlay;
}

test('le stop du média à l’écran le retire', () => {
  const overlay = showing('b');
  overlay.onStop({ reason: 'manual', jobId: 'b', guildId: 'g1' });
  assert.deepEqual(overlay.cleared, ['ended']);
});

test('le stop d’un autre média laisse le média à l’écran', () => {
  // This overlay already shows `b`; a late stop of `a` reaches it.
  const overlay = showing('b');
  overlay.onStop({ reason: 'manual', jobId: 'a', guildId: 'g1' });
  assert.deepEqual(overlay.cleared, []);
  assert.deepEqual(overlay.state.activePlayback, { jobId: 'b' });
});

test('le nom du média compte plus que sa guilde', () => {
  // Same guild, another media: the guild alone must not clear the screen.
  const overlay = showing('b', 'g1');
  overlay.onStop({ reason: 'live_ended', jobId: 'a', guildId: 'g1' });
  assert.deepEqual(overlay.cleared, []);
});

test('un stop sans média nommé retire le média de sa guilde', () => {
  // Purge and revocation name no media: they stop the whole guild.
  const overlay = showing('b', 'g1');
  overlay.onStop({ reason: 'purge', jobId: null, guildId: 'g1' });
  assert.deepEqual(overlay.cleared, ['ended']);
});

test('un stop sans média nommé d’une autre guilde est ignoré', () => {
  const overlay = showing('b', 'g1');
  overlay.onStop({ reason: 'purge', jobId: null, guildId: 'g2' });
  assert.deepEqual(overlay.cleared, []);
});

test('un stop de guilde ne retire pas un aperçu local', () => {
  // A test card or a layout preview is no job and belongs to no guild.
  const overlay = startOverlay();
  for (const payload of [
    { reason: 'purge', jobId: null, guildId: 'g1' },
    { reason: 'manual', jobId: 'a', guildId: 'g1' },
  ]) {
    overlay.onStop(payload);
    assert.deepEqual(overlay.cleared, [], JSON.stringify(payload));
  }
});

test('un stop qui ne nomme rien retire ce qui est affiché', () => {
  // The shell's own stops: overlay disabled, preview ended, guild disconnected.
  for (const payload of [{ reason: 'disabled' }, { reason: 'layout_preview_end' }, {}, null, undefined]) {
    const overlay = showing('b', 'g1');
    overlay.onStop(payload);
    assert.deepEqual(overlay.cleared, ['ended'], JSON.stringify(payload));
  }
});

test('un stop de cet appareil qui nomme un média ne retire que lui', () => {
  // « Stop here » and the catch-up of a page left behind name their media.
  const overlay = showing('b', 'g1');
  overlay.onStop({ reason: 'local', jobId: 'a' });
  assert.deepEqual(overlay.cleared, []);
  overlay.onStop({ reason: 'local', jobId: 'b' });
  assert.deepEqual(overlay.cleared, ['local']);
});

test('sans média à l’écran, le stop d’un média nommé ne fait rien', () => {
  const overlay = startOverlay();
  overlay.onStop({ reason: 'manual', jobId: 'a', guildId: 'g1' });
  assert.deepEqual(overlay.cleared, []);
});

test('un identifiant vide ne nomme aucun média, les espaces autour ne comptent pas', () => {
  for (const jobId of ['', '  ', ' b ']) {
    const overlay = showing('b', 'g1');
    overlay.onStop({ reason: 'manual', jobId, guildId: 'g1' });
    assert.deepEqual(overlay.cleared, ['ended'], `jobId ${JSON.stringify(jobId)}`);
  }
});
