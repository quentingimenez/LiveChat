// Unit tests of the overlay play flow: countdown and auto-clear rules.

import assert from 'node:assert/strict';
import test from 'node:test';

import { createOverlayLegacyPlayFlowUtils } from '../../web/dist/renderer/overlay/legacy-play-flow-utils.js';

const { runPlayFlow } = createOverlayLegacyPlayFlowUtils();

function recorder(payload) {
  const calls = [];
  const record = (name) => (...args) => {
    calls.push([name, ...args]);
  };
  return {
    calls,
    params: {
      payload,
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
    },
  };
}

const image = { kind: 'image', url: 'assets/test-media.svg' };

test('an image clears itself when its countdown ends', async () => {
  const { calls, params } = recorder({ durationSec: 5, media: image });
  await runPlayFlow(params);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 5, { autoClear: true }],
  );
  assert.deepEqual(
    calls.find(([name]) => name === 'setTimeout'),
    ['setTimeout', 5100],
  );
  assert.equal(calls.some(([name]) => name === 'pauseCountdown'), false);
});

test('a held card shows a frozen countdown and never clears itself', async () => {
  const { calls, params } = recorder({ durationSec: 10, hold: true, test: true, media: image });
  await runPlayFlow(params);
  const names = calls.map(([name]) => name);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 10, { autoClear: false }],
  );
  assert.ok(names.indexOf('pauseCountdown') > names.indexOf('startCountdown'));
  assert.equal(names.includes('setTimeout'), false);
  assert.equal(names.includes('setResetTimer'), false);
});

test('a shared pause freezes the countdown before the auto-clear timer', async () => {
  const { calls, params } = recorder({ durationSec: 12, paused: true, media: image });
  await runPlayFlow(params);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 12, { autoClear: true }],
  );
  assert.deepEqual(calls.find(([name]) => name === 'pauseCountdown'), ['pauseCountdown']);
  assert.equal(calls.some(([name]) => name === 'setTimeout'), false);
  assert.equal(calls.some(([name]) => name === 'setResetTimer'), false);
});

test('the play flow uses durationCs for the countdown and the auto-clear timer', async () => {
  // 640 cs is the exact played duration; `durationSec: 7` is only its ceiling
  // for older clients. Both the countdown and the auto-clear timer use 6.4 s.
  const { calls, params } = recorder({ durationSec: 7, durationCs: 640 });
  await runPlayFlow(params);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 6.4, { autoClear: true }],
    'the countdown starts on 6.4 s, not on 7 s',
  );
  assert.deepEqual(
    calls.find(([name]) => name === 'setTimeout'),
    ['setTimeout', 6500],
    'the auto-clear timer follows the same exact duration',
  );
});

test('a legacy payload without durationCs keeps durationSec', async () => {
  const { calls, params } = recorder({ durationSec: 7 });
  await runPlayFlow(params);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 7, { autoClear: true }],
  );
  assert.deepEqual(calls.find(([name]) => name === 'setTimeout'), ['setTimeout', 7100]);
});

test('a durationCs that is not a positive integer falls back to durationSec', async () => {
  const invalidDurationCs = [null, 0, -40, 6.4, Number.NaN, Number.POSITIVE_INFINITY];
  for (const durationCs of invalidDurationCs) {
    const { calls, params } = recorder({ durationSec: 7, durationCs });
    await runPlayFlow(params);
    assert.deepEqual(
      calls.find(([name]) => name === 'startCountdown'),
      ['startCountdown', 7, { autoClear: true }],
      `durationCs=${String(durationCs)} falls back to durationSec`,
    );
    assert.deepEqual(
      calls.find(([name]) => name === 'setTimeout'),
      ['setTimeout', 7100],
      `durationCs=${String(durationCs)} keeps the durationSec delay`,
    );
  }
});

test('a held preview starts its frozen countdown from durationCs', async () => {
  const { calls, params } = recorder({ durationSec: 7, durationCs: 640, hold: true, test: true });
  await runPlayFlow(params);
  const names = calls.map(([name]) => name);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 6.4, { autoClear: false }],
    'the held preview shows 6.4 s',
  );
  assert.ok(names.indexOf('pauseCountdown') > names.indexOf('startCountdown'));
  assert.equal(names.includes('setTimeout'), false);
  assert.equal(names.includes('setResetTimer'), false);
});

test('durationCs 601 starts the countdown on 6.01 s and clears at 6110 ms', async () => {
  // The played duration is 601 cs (6.01 s); `durationSec: 7` is only the
  // rounded ceiling a historical client would use. The countdown starts on
  // 6.01 s and the image auto-clear timer fires at 6.01 s + the existing
  // 100 ms margin, not at 7 s + 100 ms.
  const { calls, params } = recorder({ durationSec: 7, durationCs: 601, media: image });
  await runPlayFlow(params);
  assert.deepEqual(
    calls.find(([name]) => name === 'startCountdown'),
    ['startCountdown', 6.01, { autoClear: true }],
    'the countdown starts on 6.01 s, not on 7 s',
  );
  assert.deepEqual(
    calls.find(([name]) => name === 'setTimeout'),
    ['setTimeout', 6110],
    '6.01 s + the existing 100 ms margin, not 7.1 s',
  );
});

test('a non-integer durationCs (string or fraction) falls back to durationSec', async () => {
  for (const durationCs of ['640', '6.5', 6.5]) {
    const { calls, params } = recorder({ durationSec: 7, durationCs, media: image });
    await runPlayFlow(params);
    assert.deepEqual(
      calls.find(([name]) => name === 'startCountdown'),
      ['startCountdown', 7, { autoClear: true }],
      `durationCs=${JSON.stringify(durationCs)} falls back to durationSec`,
    );
    assert.deepEqual(
      calls.find(([name]) => name === 'setTimeout'),
      ['setTimeout', 7100],
      `durationCs=${JSON.stringify(durationCs)} keeps the durationSec delay`,
    );
  }
});
