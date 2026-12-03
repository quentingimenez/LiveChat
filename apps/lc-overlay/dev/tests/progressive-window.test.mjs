// Progressive windows: a growing stream begins at its `startCs` and can only
// seek inside what it has already buffered. These tests pin the pure decisions
// the overlay makes for such a media: URL rewriting, playability, absolute
// position, refusal retries, the seek plan and the play-start offset rule.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  fallbackSeekTarget,
  isPlayable,
  mediaPosition,
  nextWindowRetry,
  planSeek,
  progressiveBaseSec,
  windowUrl,
} from '../../web/app/core/progressive-window.js';
import { createOverlayLegacyMediaRenderUtils } from '../../web/dist/renderer/overlay/legacy-media-render-utils.js';

const { renderMedia } = createOverlayLegacyMediaRenderUtils();

// Signed media URL as the server emits it: `startCs` is not part of the
// signature, every other parameter must survive a window reload.
const MEDIA_URL =
  'https://api.test/overlay/media/asset-1?clientId=client-1&exp=1735689600&sig=signature';

function timeRanges(...ranges) {
  return {
    length: ranges.length,
    start: (index) => ranges[index][0],
    end: (index) => ranges[index][1],
  };
}

class FakeElement {
  constructor() {
    this.listeners = {};
    this.srcHistory = [];
    this.currentTime = 0;
    this.paused = false;
    this.playCalls = 0;
    this.loadCalls = 0;
    this.buffered = { length: 0, start: () => 0, end: () => 0 };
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

  addEventListener(name, handler) {
    (this.listeners[name] ||= []).push(handler);
  }

  removeEventListener(name, handler) {
    const handlers = this.listeners[name] || [];
    const index = handlers.indexOf(handler);
    if (index >= 0) {
      handlers.splice(index, 1);
    }
  }

  dispatch(name) {
    for (const handler of [...(this.listeners[name] || [])]) {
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

test('window_url_sets_and_replaces_start_cs', () => {
  // `clientId`, `exp` and `sig` are kept, the `#t=` fragment is dropped, and
  // an existing `startCs` is replaced instead of duplicated.
  assert.equal(windowUrl(`${MEDIA_URL}&startCs=900#t=9`, 1234), `${MEDIA_URL}&startCs=1234`);
  assert.equal(windowUrl(MEDIA_URL, 1234), `${MEDIA_URL}&startCs=1234`);
});

test('window_url_zero_removes_start_cs', () => {
  assert.equal(windowUrl(`${MEDIA_URL}&startCs=900`, 0), MEDIA_URL);
  assert.equal(
    windowUrl('https://api.test/overlay/media/a?startCs=5&clientId=c', 0),
    'https://api.test/overlay/media/a?clientId=c',
  );
});

test('window_url_keeps_an_invalid_url_unchanged', () => {
  assert.equal(windowUrl('not a url', 1234), 'not a url');
});

test('a_target_inside_buffered_is_playable', () => {
  const element = { buffered: timeRanges([0, 5], [10, 20]) };
  assert.equal(isPlayable(element, 4.5, 0), true);
  // The stream grows under the player: the end keeps a small tolerance.
  assert.equal(isPlayable(element, 5.2, 0), true);
  assert.equal(isPlayable(element, 5.3, 0), false);
  // The target is relative to the window the element currently starts at.
  assert.equal(isPlayable(element, 14, 10), true);
  // No buffered range: nothing can be played without a window.
  assert.equal(isPlayable({}, 1, 0), false);
  assert.equal(isPlayable({ buffered: timeRanges() }, 1, 0), false);
});

test('a_target_past_buffered_needs_a_window', () => {
  const element = { buffered: timeRanges([0, 5]) };
  assert.equal(isPlayable(element, 18.5, 10), false);

  const plan = planSeek({ progressive: { url: MEDIA_URL, baseSec: 10 }, element }, 18500);
  assert.equal(plan.kind, 'window');
  assert.equal(plan.baseSec, 18.5);
  assert.equal(new URL(plan.url).searchParams.get('startCs'), '1850');
});

test('a_target_before_the_window_base_needs_a_window', () => {
  const element = { buffered: timeRanges([0, 5]) };
  assert.equal(isPlayable(element, 8, 10), false);

  const plan = planSeek({ progressive: { url: MEDIA_URL, baseSec: 10 }, element }, 8000);
  assert.equal(plan.kind, 'window');
  assert.equal(plan.baseSec, 8);
  assert.equal(new URL(plan.url).searchParams.get('startCs'), '800');
});

test('a_seek_inside_the_current_window_sets_the_relative_position', () => {
  const element = { buffered: timeRanges([0, 5]) };
  const plan = planSeek({ progressive: { url: MEDIA_URL, baseSec: 10 }, element }, 12500);
  assert.deepEqual(plan, { kind: 'seek', currentTime: 2.5 });
});

test('a_seek_without_progressive_state_keeps_the_absolute_position', () => {
  const plan = planSeek({ progressive: null, element: {} }, 12345);
  assert.deepEqual(plan, { kind: 'seek', currentTime: 12.345 });
});

test('position_adds_the_window_base', () => {
  assert.equal(mediaPosition({ currentTime: 3.5 }, 12), 15.5);
  assert.equal(mediaPosition({ currentTime: 0 }, 0), 0);
});

test('progressive_base_reads_the_payload', () => {
  assert.equal(progressiveBaseSec({ progressiveStartCs: 0 }), 0);
  assert.equal(progressiveBaseSec({ progressiveStartCs: 1234 }), 12.34);
  for (const payload of [
    null,
    undefined,
    {},
    { progressiveStartCs: null },
    { progressiveStartCs: '1234' },
    { progressiveStartCs: Number.NaN },
    { progressiveStartCs: -1 },
    { progressiveStartCs: Number.POSITIVE_INFINITY },
  ]) {
    assert.equal(progressiveBaseSec(payload), null, JSON.stringify(payload));
  }
});

test('refused_windows_are_retried_then_given_up', () => {
  for (const attempt of [1, 2, 3, 4, 5]) {
    assert.equal(nextWindowRetry(attempt), 1000, `attempt ${attempt}`);
  }
  assert.equal(nextWindowRetry(6), null);
  assert.equal(nextWindowRetry(0), null);
  assert.equal(nextWindowRetry(1.5), null);
});

// The real render path on a minimal fake media element: a progressive payload
// already begins at its offset, so applying the offset again would skip it.
async function renderPayload(mediaPayload) {
  const element = new FakeElement();
  const state = {};
  const appliedOffsets = [];
  const timers = [];
  const clearedTimers = [];
  await renderMedia({
    payload: { jobId: 'job-1', media: mediaPayload },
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
    applyMediaStartOffset: (_element, offset) => appliedOffsets.push(offset),
    resolveStartOffsetSec: () => 12.34,
    resumeCountdown: () => {},
    pauseCountdown: () => {},
    setPlaybackState: () => {},
    clearOverlay: () => {},
    logAutoplayError: () => {},
    setTimeout: (callback, delayMs) => {
      timers.push({ id: timers.length + 1, callback, delayMs });
      return timers.length;
    },
    clearTimeout: (timeoutId) => {
      clearedTimers.push(timeoutId);
    },
  });
  return { element, state, appliedOffsets, timers, clearedTimers };
}

// Drive the real fallback path: five refused windows retried, then the sixth
// refusal makes the stream play from its start.
async function renderFallback() {
  const rendered = await renderPayload({
    kind: 'video',
    url: `${MEDIA_URL}&startCs=1234`,
    progressiveStartCs: 1234,
  });
  for (let attempt = 1; attempt <= 5; attempt += 1) {
    rendered.element.dispatch('error');
    assert.equal(rendered.state.progressive.attempt, attempt);
    rendered.timers[rendered.timers.length - 1].callback();
  }
  rendered.element.dispatch('error');
  assert.equal(rendered.state.progressive.fallback, true);
  return rendered;
}

test('a_progressive_payload_does_not_apply_the_start_offset', async () => {
  const { state, appliedOffsets } = await renderPayload({
    kind: 'video',
    url: `${MEDIA_URL}&startCs=1234`,
    startOffsetCs: 1234,
    startOffsetSec: 12,
    progressiveStartCs: 1234,
  });

  assert.deepEqual(appliedOffsets, []);
  assert.equal(state.progressive.url, `${MEDIA_URL}&startCs=1234`);
  assert.equal(state.progressive.baseSec, 12.34);
  assert.equal(state.progressive.attempt, 0);
});

test('a_non_progressive_payload_still_applies_the_start_offset', async () => {
  const { state, appliedOffsets } = await renderPayload({
    kind: 'video',
    url: MEDIA_URL,
    startOffsetCs: 1234,
    startOffsetSec: 12,
  });

  assert.deepEqual(appliedOffsets, [12.34]);
  assert.equal(state.progressive, null);
});

test('a_refused_window_is_retried_with_the_same_source', async () => {
  const { element, state, timers } = await renderPayload({
    kind: 'video',
    url: `${MEDIA_URL}&startCs=1234`,
    progressiveStartCs: 1234,
  });
  const windowUrl = element.src;

  element.dispatch('error');
  assert.equal(state.progressive.attempt, 1);
  assert.equal(timers.length, 1);
  assert.equal(timers[0].delayMs, 1000);
  assert.equal(element.loadCalls, 0, 'the reload waits for the retry delay');

  timers[0].callback();
  assert.equal(element.src, windowUrl);
  assert.equal(element.loadCalls, 1, 'the same window is loaded again');
});

test('a_window_refused_every_time_falls_back_to_the_stream_start', async () => {
  const warnings = [];
  const originalWarn = console.warn;
  console.warn = (...args) => warnings.push(args.join(' '));
  try {
    const { element, state, timers } = await renderPayload({
      kind: 'video',
      url: `${MEDIA_URL}&startCs=1234`,
      progressiveStartCs: 1234,
    });

    for (let attempt = 1; attempt <= 5; attempt += 1) {
      element.dispatch('error');
      assert.equal(state.progressive.attempt, attempt);
      const timer = timers[timers.length - 1];
      assert.equal(timer.delayMs, 1000);
      timer.callback();
    }
    // The sixth refusal gives up on windows.
    element.dispatch('error');
    assert.equal(state.progressive.fallback, true);
    assert.equal(state.progressive.baseSec, 0);
    assert.equal(element.src, MEDIA_URL);
    assert.equal(element.loadCalls, 6, 'five retries then the fallback load');

    element.dispatch('canplay');
    assert.match(warnings[warnings.length - 1], /progressive window unavailable: playing from the start/);
  } finally {
    console.warn = originalWarn;
  }
});

test('fallback_target_waits_for_the_target_to_be_buffered', () => {
  const element = { buffered: timeRanges([0, 5]), src: MEDIA_URL, currentSrc: MEDIA_URL };
  assert.equal(fallbackSeekTarget({ fallback: true, targetSec: 12.34 }, element), null);

  element.buffered = timeRanges([0, 20]);
  assert.equal(fallbackSeekTarget({ fallback: true, targetSec: 12.34 }, element), 12.34);
});

test('fallback_target_needs_the_fallback_state', () => {
  const element = { buffered: timeRanges([0, 20]), src: MEDIA_URL, currentSrc: MEDIA_URL };
  assert.equal(fallbackSeekTarget({ fallback: false, targetSec: 12.34 }, element), null);
  assert.equal(fallbackSeekTarget({ targetSec: 12.34 }, element), null);
  assert.equal(fallbackSeekTarget(null, element), null);
});

test('fallback_target_is_not_applied_on_a_window_source', () => {
  const element = {
    buffered: timeRanges([0, 20]),
    src: `${MEDIA_URL}&startCs=5000`,
    currentSrc: `${MEDIA_URL}&startCs=5000`,
  };
  assert.equal(fallbackSeekTarget({ fallback: true, targetSec: 12.34 }, element), null);
});

test('a_stale_fallback_canplay_does_not_seek_a_new_window', async () => {
  // A seek loaded a window (with `startCs`) on the element while the fallback
  // `canplay` was pending: the absolute target would land on the window's own
  // timeline, so the listener must not apply it.
  const { element, state } = await renderFallback();
  element.buffered = timeRanges([0, 20]);
  element.currentTime = 0;
  element.src = `${MEDIA_URL}&startCs=5000`;

  element.dispatch('canplay');

  assert.equal(state.progressive.fallback, true);
  assert.equal(element.currentTime, 0);
});

test('fallback_reaches_the_wanted_position_once_it_is_buffered', async () => {
  const { element, state, timers, clearedTimers } = await renderFallback();
  const targetSec = state.progressive.targetSec;
  assert.equal(targetSec, 12.34);

  // Playing from 0 keeps going while the target is not buffered: nothing is
  // paused, the guild countdown keeps driving the play.
  element.dispatch('progress');
  assert.equal(element.currentTime, 0);

  element.buffered = timeRanges([0, targetSec + 2]);
  element.dispatch('timeupdate');

  assert.equal(element.currentTime, targetSec);
  assert.equal((element.listeners.progress || []).length, 0, 'the progress listener is removed');
  assert.equal((element.listeners.timeupdate || []).length, 0, 'the timeupdate listener is removed');
  const watchTimer = timers.find((timer) => timer.delayMs === 60000);
  assert.ok(watchTimer, 'the fallback waits at most a minute');
  assert.ok(clearedTimers.includes(watchTimer.id), 'the give-up timer is cleared');
});

test('fallback_seeks_to_the_latest_seek_target', async () => {
  const { element, state } = await renderFallback();
  // A seek during the fallback (onSeek) updates the wanted position.
  state.progressive.targetSec = 20;
  element.buffered = timeRanges([0, 21]);

  element.dispatch('progress');

  assert.equal(element.currentTime, 20);
});

test('fallback_stops_waiting_after_a_minute', async () => {
  const { element, state, timers } = await renderFallback();
  const watchTimer = timers.find((timer) => timer.delayMs === 60000);
  assert.ok(watchTimer);

  watchTimer.callback();
  assert.equal((element.listeners.progress || []).length, 0);

  element.buffered = timeRanges([0, state.progressive.targetSec + 1]);
  element.dispatch('progress');
  assert.equal(element.currentTime, 0, 'the target is abandoned after the one-minute wait');
});

test('fallback_stops_when_a_new_play_replaces_the_progressive_state', async () => {
  const { element, state } = await renderFallback();
  const fallbackProgressive = state.progressive;
  state.progressive = { url: MEDIA_URL, baseSec: 50, attempt: 0, targetSec: 50, fallback: true };
  element.buffered = timeRanges([0, 60]);

  element.dispatch('progress');

  assert.equal(fallbackProgressive.fallback, true);
  assert.equal(element.currentTime, 0, 'the listener only follows the state object it was started for');
  assert.equal((element.listeners.progress || []).length, 0);
  assert.equal((element.listeners.timeupdate || []).length, 0);
});
