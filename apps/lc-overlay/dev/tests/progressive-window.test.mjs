// Progressive windows: a growing stream begins at its `startCs` and has no
// byte ranges, so the overlay fetches windows and keeps them in one buffer.
// These tests pin the pure decisions behind it (URL rewriting, the received
// range holding a position, which window to fetch next, refusal retries, the
// payload base) and how the render path plays such a media: through the
// progressive player, never with the legacy start offset applied again.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  CONTINUE_AHEAD_SEC,
  bufferedRangeAt,
  nextWindowRetry,
  planFetch,
  progressiveBaseSec,
  windowUrl,
} from '../../web/app/core/progressive-window.js';
import { createOverlayLegacyMediaRenderUtils } from '../../web/dist/renderer/overlay/legacy-media-render-utils.js';
import { FakeMediaElement, PLAIN_HEAD, createFakeEnv, flush, timeRanges } from './helpers/fake-media-source.mjs';

const { renderMedia } = createOverlayLegacyMediaRenderUtils();

// Signed media URL as the server emits it: `startCs` is not part of the
// signature, every other parameter must survive a new window.
const MEDIA_URL =
  'https://api.test/overlay/media/asset-1?clientId=client-1&exp=1735689600&sig=signature';

function ranges(...spans) {
  return timeRanges(spans);
}

test('window_url_sets_and_replaces_start_cs', () => {
  // `clientId`, `exp` and `sig` are kept, the `#t=` fragment is dropped, and
  // an existing `startCs` is replaced instead of duplicated.
  assert.equal(windowUrl(`${MEDIA_URL}&startCs=900#t=9`, 1234), `${MEDIA_URL}&startCs=1234`);
  assert.equal(windowUrl(MEDIA_URL, 1234), `${MEDIA_URL}&startCs=1234`);
  assert.equal(windowUrl(MEDIA_URL, 1234.4), `${MEDIA_URL}&startCs=1234`);
});

test('window_url_zero_removes_start_cs', () => {
  assert.equal(windowUrl(`${MEDIA_URL}&startCs=900`, 0), MEDIA_URL);
  assert.equal(windowUrl(`${MEDIA_URL}&startCs=900`, -5), MEDIA_URL);
  assert.equal(windowUrl(`${MEDIA_URL}&startCs=900`, Number.NaN), MEDIA_URL);
  assert.equal(
    windowUrl('https://api.test/overlay/media/a?startCs=5&clientId=c', 0),
    'https://api.test/overlay/media/a?clientId=c',
  );
});

test('window_url_keeps_an_invalid_url_unchanged', () => {
  assert.equal(windowUrl('not a url', 1234), 'not a url');
});

test('the_range_holding_a_position_is_found', () => {
  const held = ranges([0, 5], [10, 20]);
  assert.deepEqual(bufferedRangeAt(held, 0), { startSec: 0, endSec: 5 });
  assert.deepEqual(bufferedRangeAt(held, 14), { startSec: 10, endSec: 20 });
  // The window feeding a range is about to append what follows its end.
  assert.deepEqual(bufferedRangeAt(held, 5.25), { startSec: 0, endSec: 5 });
  assert.equal(bufferedRangeAt(held, 5.3), null);
  assert.equal(bufferedRangeAt(held, 9.9), null);
  assert.equal(bufferedRangeAt(held, 20.3), null);
});

test('no_range_holds_a_position_without_data', () => {
  // `null`: the buffer does not exist before the first window answers.
  assert.equal(bufferedRangeAt(null, 1), null);
  assert.equal(bufferedRangeAt(ranges(), 1), null);
  assert.equal(bufferedRangeAt(ranges([0, 5]), Number.NaN), null);
});

test('a_position_never_received_starts_a_window_there', () => {
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 10]), positionSec: 60, endSec: 90, active: null, fallback: false }),
    { kind: 'start', startCs: 6000 },
  );
  // Rounded down: the window overlaps what was received instead of leaving a
  // gap the playback would stop at.
  assert.deepEqual(
    planFetch({ buffered: ranges(), positionSec: 12.345, endSec: 90, active: null, fallback: false }),
    { kind: 'start', startCs: 1234 },
  );
  assert.deepEqual(
    planFetch({ buffered: null, positionSec: 0, endSec: 90, active: null, fallback: false }),
    { kind: 'start', startCs: 0 },
  );
});

test('a_received_position_starts_a_window_where_its_range_stops', () => {
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 10], [60, 70]), positionSec: 5, endSec: 90, active: { frontierSec: 70 }, fallback: false }),
    { kind: 'start', startCs: 1000 },
  );
});

test('the_window_feeding_the_position_is_kept', () => {
  const buffered = ranges([0, 10], [60, 70]);
  assert.deepEqual(
    planFetch({ buffered, positionSec: 62, endSec: 90, active: { frontierSec: 70 }, fallback: false }),
    { kind: 'keep' },
  );
  assert.deepEqual(
    planFetch({ buffered, positionSec: 62, endSec: 90, active: { frontierSec: 70.25 }, fallback: false }),
    { kind: 'keep' },
  );
  assert.deepEqual(
    planFetch({ buffered, positionSec: 62, endSec: 90, active: { frontierSec: 70.3 }, fallback: false }),
    { kind: 'start', startCs: 7000 },
  );
  // A window just starting at the position feeds it.
  assert.deepEqual(
    planFetch({ buffered: ranges(), positionSec: 40, endSec: 90, active: { frontierSec: 40 }, fallback: false }),
    { kind: 'keep' },
  );
});

test('everything_received_up_to_the_end_needs_nothing', () => {
  assert.deepEqual(
    planFetch({ buffered: ranges([60, 89.95]), positionSec: 62, endSec: 90, active: null, fallback: false }),
    { kind: 'none' },
  );
  // A window still feeding another place is stopped, even one at the start.
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 10], [60, 90]), positionSec: 62, endSec: 90, active: { frontierSec: 10 }, fallback: false }),
    { kind: 'none' },
  );
  for (const fallback of [false, true]) {
    assert.deepEqual(
      planFetch({ buffered: ranges([0, 90]), positionSec: 5, endSec: 90, active: { frontierSec: 0 }, fallback }),
      { kind: 'none' },
    );
  }
  // An eighth of a second short of the end reaches it.
  assert.deepEqual(
    planFetch({ buffered: ranges([60, 89.875]), positionSec: 62, endSec: 90, active: null, fallback: false }),
    { kind: 'none' },
  );
  assert.deepEqual(
    planFetch({ buffered: ranges([60, 89.85]), positionSec: 75, endSec: 90, active: null, fallback: false }),
    { kind: 'start', startCs: 8985 },
  );
});

test('what_follows_a_long_received_part_waits_for_the_playback', () => {
  const buffered = ranges([0, 40]);
  // Fifteen seconds before the end of the received part, it is fetched.
  assert.equal(CONTINUE_AHEAD_SEC, 15);
  assert.deepEqual(planFetch({ buffered, positionSec: 25, endSec: 90, active: null, fallback: false }), {
    kind: 'start',
    startCs: 4000,
  });
  assert.deepEqual(planFetch({ buffered, positionSec: 24.99, endSec: 90, active: null, fallback: false }), {
    kind: 'wait',
  });
  // A window already feeding it is kept; one elsewhere is not.
  assert.deepEqual(
    planFetch({ buffered, positionSec: 5, endSec: 90, active: { frontierSec: 40 }, fallback: false }),
    { kind: 'keep' },
  );
  assert.deepEqual(
    planFetch({ buffered, positionSec: 5, endSec: 90, active: { frontierSec: 70 }, fallback: false }),
    { kind: 'wait' },
  );
  // Of an unknown length too.
  assert.deepEqual(
    planFetch({ buffered, positionSec: 5, endSec: Number.POSITIVE_INFINITY, active: null, fallback: false }),
    { kind: 'wait' },
  );
});

test('a_position_before_the_media_of_its_window_belongs_to_it', () => {
  // The window at 10 began its media at 10.0667 (a track that starts late).
  const buffered = ranges([0, 5], [10.0667, 30]);
  const gaps = [{ startSec: 10, endSec: 10.0667 }];
  assert.deepEqual(bufferedRangeAt(buffered, 10, gaps), { startSec: 10, endSec: 30 });
  assert.deepEqual(bufferedRangeAt(buffered, 10.03, gaps), { startSec: 10, endSec: 30 });
  assert.equal(bufferedRangeAt(buffered, 10.03), null);
  assert.equal(bufferedRangeAt(buffered, 9.99, gaps), null);
  assert.equal(bufferedRangeAt(buffered, 35, gaps), null, 'past the media that follows it');
  // A gap whose media the browser dropped holds nothing.
  assert.equal(bufferedRangeAt(ranges([0, 5]), 10.03, gaps), null);
  // Its window is not fetched again: what follows it is.
  const short = ranges([0, 5], [10.0667, 20]);
  assert.deepEqual(planFetch({ buffered: short, gaps, positionSec: 10, endSec: 90, active: null, fallback: false }), {
    kind: 'start',
    startCs: 2000,
  });
  assert.deepEqual(
    planFetch({ buffered: short, gaps, positionSec: 10, endSec: 90, active: { frontierSec: 20 }, fallback: false }),
    { kind: 'keep' },
  );
});

test('an_unknown_end_keeps_fetching', () => {
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 10]), positionSec: 2, endSec: Number.POSITIVE_INFINITY, active: null, fallback: false }),
    { kind: 'start', startCs: 1000 },
  );
});

test('after_every_refusal_only_the_stream_start_is_fetched', () => {
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 10]), positionSec: 60, endSec: 90, active: null, fallback: true }),
    { kind: 'start', startCs: 0 },
  );
  // The stream from its start reaches any later position, slowly: kept.
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 10]), positionSec: 60, endSec: 90, active: { frontierSec: 10 }, fallback: true }),
    { kind: 'keep' },
  );
  assert.deepEqual(
    planFetch({ buffered: ranges([0, 30]), positionSec: 5, endSec: 90, active: { frontierSec: 30.25 }, fallback: true }),
    { kind: 'keep' },
  );
  // A position behind what it reached was dropped: the stream starts again.
  assert.deepEqual(
    planFetch({ buffered: ranges([20, 40]), positionSec: 5, endSec: 90, active: { frontierSec: 40 }, fallback: true }),
    { kind: 'start', startCs: 0 },
  );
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

class FakeContainer {
  constructor() {
    this.children = [];
  }

  appendChild(child) {
    this.children.push(child);
    return child;
  }
}
globalThis.HTMLElement = FakeContainer;

// The real render path, with fake Media Source Extensions.
async function renderPayload(mediaPayload, { env, attached = true, state = {}, document } = {}) {
  const fake = createFakeEnv();
  const element = new FakeMediaElement(fake);
  const appliedOffsets = [];
  const errors = [];
  const warnings = [];
  await renderMedia({
    payload: { jobId: 'job-1', media: mediaPayload },
    state,
    document,
    progressiveEnv: env === undefined ? fake.env : env,
    buildAuthorizedMediaUrl: (url) => url,
    setActiveObjectUrl: () => {},
    createMediaElement: () => element,
    attachMediaDiagnostics: () => {},
    ensureMediaFrame: () => new FakeContainer(),
    mediaLayer: new FakeContainer(),
    attachMediaElement: () => attached,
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
    logAutoplayError: (...args) => errors.push(args),
    logMediaWarning: (message) => warnings.push(message),
    setTimeout: fake.env.setTimeout,
    clearTimeout: fake.env.clearTimeout,
  });
  return { fake, element, state, appliedOffsets, errors, warnings };
}

const progressivePayload = {
  kind: 'video',
  url: `${MEDIA_URL}&startCs=1234`,
  startOffsetCs: 1234,
  startOffsetSec: 12,
  progressiveStartCs: 1234,
  durationSec: 90,
};

test('a_progressive_payload_plays_through_its_player_without_the_start_offset', async () => {
  const { fake, element, state, appliedOffsets } = await renderPayload(progressivePayload);
  await flush();

  assert.deepEqual(appliedOffsets, []);
  assert.equal(state.progressive.url, `${MEDIA_URL}&startCs=1234`);
  assert.equal(state.progressive.baseSec, 12.34);
  assert.ok(state.progressive.player, 'the player keeps what it receives');
  assert.deepEqual(element.srcHistory, [state.progressive.player.objectUrl]);
  assert.equal(fake.requests.length, 1);
  assert.equal(fake.requests[0].url, `${MEDIA_URL}&startCs=1234`);
  assert.equal(element.playCalls, 1);
});

test('a_non_progressive_payload_still_applies_the_start_offset', async () => {
  const { fake, element, state, appliedOffsets } = await renderPayload({
    kind: 'video',
    url: MEDIA_URL,
    startOffsetCs: 1234,
    startOffsetSec: 12,
  });

  assert.deepEqual(appliedOffsets, [12.34]);
  assert.equal(state.progressive, null);
  assert.deepEqual(element.srcHistory, [MEDIA_URL]);
  assert.equal(fake.FakeMediaSource.instances.length, 0);
});

test('a_progressive_payload_without_media_source_plays_the_stream_as_it_comes', async () => {
  const { element, state, appliedOffsets } = await renderPayload(progressivePayload, { env: null });

  assert.deepEqual(element.srcHistory, [`${MEDIA_URL}&startCs=1234`]);
  assert.equal(state.progressive.player, null);
  assert.equal(state.progressive.baseSec, 12.34);
  assert.deepEqual(appliedOffsets, []);
});

test('a_new_render_stops_the_previous_player', async () => {
  const first = await renderPayload(progressivePayload);
  await flush();
  const previous = first.state.progressive.player;

  await renderPayload({ kind: 'video', url: MEDIA_URL }, { state: first.state });
  previous.seek(60);
  await flush();

  assert.equal(first.fake.requests[0].aborted, true);
  assert.equal(first.fake.requests.length, 1, 'the old player fetches nothing more');
  assert.ok(first.fake.revoked.includes(previous.objectUrl));
});

test('a_media_that_could_not_be_attached_stops_its_player', async () => {
  const { fake, state } = await renderPayload(progressivePayload, { attached: false });
  await flush();

  assert.equal(state.progressive, null);
  assert.equal(fake.requests.length === 0 || fake.requests[0].aborted, true);
  assert.equal(fake.revoked.length, 1);
});

test('a_complete_file_is_played_directly_from_the_position', async () => {
  const { fake, element, state } = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 });
  await flush();
  // The media was moved to 40 s before anything arrived; the window asked
  // there answers with the complete file.
  state.progressive.player.seek(40);
  const stream = fake.requests[fake.requests.length - 1].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();

  assert.equal(state.progressive, null, 'a complete file seeks by itself');
  assert.equal(element.src, MEDIA_URL);
  element.time = 0;
  element.dispatch('loadedmetadata');
  assert.equal(element.currentTime, 40);
  assert.equal(element.playCalls, 2);
});

test('a_complete_file_arriving_after_the_media_left_is_ignored', async () => {
  const { fake, element, state } = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 });
  await flush();
  const progressive = state.progressive;
  state.activePlayableElement = null;
  const stream = fake.requests[0].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();

  assert.equal(state.progressive, progressive);
  assert.equal(element.src, progressive.player.objectUrl);
  assert.equal(element.playCalls, 1);
});

test('a_complete_file_stays_paused_when_the_guild_is_paused', async () => {
  const { fake, element, state } = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 }, {
    state: { guildPaused: true },
  });
  await flush();
  const stream = fake.requests[0].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();

  assert.equal(element.src, MEDIA_URL);
  assert.equal(element.playCalls, 0);
});

test('a_progressive_player_reports_through_the_media_log', async () => {
  const { fake, warnings } = await renderPayload(progressivePayload);
  await flush();

  fake.requests[0].respond(403);
  await flush();

  assert.deepEqual(warnings, ['progressive stream failed: HTTP 403, address refused']);
});

// A page that copies the picture on screen: `canvas.toDataURL` gives
// `copy-of-<width>x<height>` (or throws `refusal`).
function copyingDocument({ refusal = null } = {}) {
  const canvases = [];
  return {
    canvases,
    createElement(tagName) {
      if (tagName !== 'canvas') {
        return { className: '', setAttribute() {}, classList: { add() {}, remove() {} } };
      }
      const canvas = {
        width: 0,
        height: 0,
        drawn: [],
        // As a canvas: no context of an unknown kind.
        getContext: (kind) => (kind === '2d' ? { drawImage: (source, ...box) => canvas.drawn.push({ source, box }) } : null),
        toDataURL(type) {
          if (refusal) {
            throw refusal;
          }
          return `data:${type};copy-of-${canvas.width}x${canvas.height}`;
        },
      };
      canvases.push(canvas);
      return canvas;
    },
  };
}

// The progressive media at 40 s showed a 640x360 picture; the window there
// answers with the complete file.
async function completeFileOverPicture(document, { videoWidth = 640, videoHeight = 360 } = {}) {
  const rendered = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 }, { document });
  await flush();
  rendered.element.videoWidth = videoWidth;
  rendered.element.videoHeight = videoHeight;
  rendered.state.progressive.player.seek(40);
  const stream = rendered.fake.requests[rendered.fake.requests.length - 1].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();
  return rendered;
}

test('a_complete_file_keeps_the_last_picture_until_it_shows_its_own', async () => {
  const document = copyingDocument();
  const { element } = await completeFileOverPicture(document);

  // A new source blanks the element until its first picture: the last one
  // stays on screen as its poster meanwhile.
  assert.equal(element.src, MEDIA_URL);
  assert.equal(element.poster, 'data:image/jpeg;copy-of-640x360');
  assert.deepEqual(document.canvases[0].drawn, [{ source: element, box: [0, 0, 640, 360] }]);
  const listeners = (name) => (element.listeners[name] ?? []).length;
  const before = { seeked: listeners('seeked'), loadeddata: listeners('loadeddata') };
  element.time = 0;
  element.dispatch('loadedmetadata');
  element.dispatch('loadeddata');
  assert.equal(element.poster, 'data:image/jpeg;copy-of-640x360', 'still loading the position');

  element.dispatch('seeked');
  assert.equal(element.poster, undefined, 'the file shows its own picture');
  assert.deepEqual({ seeked: listeners('seeked'), loadeddata: listeners('loadeddata') }, before, 'nothing left behind');
});

test('a_complete_file_from_the_start_drops_the_copy_with_its_first_picture', async () => {
  const document = copyingDocument();
  const { fake, element, state } = await renderPayload(
    { ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 },
    { document },
  );
  await flush();
  element.videoWidth = 320;
  element.videoHeight = 180;
  fake.requests[0].respond(200).push(PLAIN_HEAD);
  await flush();
  assert.equal(state.progressive, null);
  assert.equal(element.poster, 'data:image/jpeg;copy-of-320x180');
  const listeners = () => (element.listeners.loadeddata ?? []).length;
  const before = listeners();

  element.dispatch('loadedmetadata');
  element.dispatch('loadeddata');

  assert.equal(element.poster, undefined);
  assert.equal(listeners(), before, 'nothing left behind');
});

test('a_complete_file_without_a_picture_to_copy_plays_at_once', async () => {
  // A sound (no picture), and a picture the page may not read.
  // No poster at all: the page would make one of any value (`undefined`
  // included) an image to load.
  for (const size of [{ videoWidth: 0 }, { videoHeight: 0 }]) {
    const sound = copyingDocument();
    const silent = await completeFileOverPicture(sound, size);
    assert.equal(silent.element.src, MEDIA_URL);
    assert.equal(sound.canvases.length, 0, JSON.stringify(size));
    assert.equal('poster' in silent.element, false);
  }

  const refusing = copyingDocument({ refusal: new Error('SecurityError') });
  const tainted = await completeFileOverPicture(refusing);
  assert.equal(tainted.element.src, MEDIA_URL);
  assert.equal('poster' in tainted.element, false);
  assert.deepEqual(tainted.errors, []);
});

test('a_complete_file_from_the_start_is_not_sought', async () => {
  const { fake, element } = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 });
  await flush();
  const stream = fake.requests[0].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();
  const seeksBefore = element.seeks.length;

  element.dispatch('loadedmetadata');
  element.dispatch('loadedmetadata');

  assert.equal(element.src, MEDIA_URL);
  assert.equal(element.seeks.length, seeksBefore);
});

test('a_complete_file_seeks_once_to_the_position', async () => {
  const { fake, element, state } = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 });
  await flush();
  state.progressive.player.seek(40);
  const stream = fake.requests[fake.requests.length - 1].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();

  element.time = 0;
  element.dispatch('loadedmetadata');
  element.time = 5;
  element.dispatch('loadedmetadata');

  assert.equal(element.currentTime, 5, 'a later load keeps its own position');
});

test('a_complete_file_that_cannot_play_is_logged', async () => {
  const { fake, element, errors } = await renderPayload({ ...progressivePayload, url: MEDIA_URL, progressiveStartCs: 0 });
  await flush();
  const refusal = new Error('NotAllowedError');
  element.play = () => Promise.reject(refusal);
  const stream = fake.requests[0].respond(200);
  stream.push(PLAIN_HEAD);
  await flush();

  assert.deepEqual(errors, [['Complete media play failed:', refusal]]);
});

test('a_stream_played_without_player_is_replaced_and_dropped_cleanly', async () => {
  const first = await renderPayload(progressivePayload, { env: null });
  assert.equal(first.state.progressive.player, null);

  await renderPayload({ kind: 'video', url: MEDIA_URL }, { state: first.state });
  assert.equal(first.state.progressive, null);

  for (const payload of [{ kind: 'video', url: MEDIA_URL }, progressivePayload]) {
    const { state } = await renderPayload(payload, { env: null, attached: false });
    assert.equal(state.progressive, null);
  }
});
