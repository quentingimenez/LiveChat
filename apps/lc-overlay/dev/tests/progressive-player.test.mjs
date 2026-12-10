// The progressive player keeps what it received of a media still being
// downloaded. These tests drive the real player on fake Media Source
// Extensions and a fake `fetch`, and protect what the overlay shows:
// - the element never changes source, so a seek never blanks the picture;
// - a position received once plays again without a request;
// - a position the browser dropped to make room is fetched again;
// - refused windows are retried, then the stream plays from its start, which
//   gives up the position after a while;
// - what follows the received part is fetched once the playback nears it;
// - the stream is declared ended only when nothing is missing up to the end,
//   never on a cut;
// - a track that starts late plays in time with the other (real ffmpeg
//   windows, read as Chromium reads them);
// - a stream that cannot be played makes the element fail;
// - the complete file of a media whose ingestion ended is handed over, but
//   only once the position is no longer in memory.

import assert from 'node:assert/strict';
import test, { afterEach } from 'node:test';

import { createProgressivePlayer } from '../../web/app/core/progressive-player.js';
import {
  FRAGMENTED_HEAD,
  FakeMediaElement,
  PICTURE_LATE_WINDOW,
  PLAIN_HEAD,
  SEEK_WINDOW,
  SOUND_LATE_WINDOW,
  WaitingMediaElement,
  createFakeEnv,
  flush,
  mediaChunk,
} from './helpers/fake-media-source.mjs';

const MEDIA_URL = 'https://api.test/overlay/media/asset-1?clientId=client-1&exp=1735689600&sig=signature';

// The player never leaves a rejected promise behind: in the page, each would
// be an uncaught error (an append or an end of stream the browser refused).
const unhandled = [];
process.on('unhandledRejection', (reason) => unhandled.push(reason));
afterEach(async () => {
  await flush();
  assert.deepEqual(unhandled.splice(0), []);
});

function startPlayer({
  baseSec = 0,
  durationSec = 90,
  supported = true,
  holdOpen = false,
  parseMp4 = false,
  url = MEDIA_URL,
  Element = FakeMediaElement,
} = {}) {
  const fake = createFakeEnv({ supported, parseMp4 });
  const element = new Element(fake);
  element.holdOpen = holdOpen;
  const logs = [];
  const direct = [];
  const player = createProgressivePlayer({
    element,
    url,
    baseSec,
    durationSec,
    env: fake.env,
    onDirect: (url, positionSec) => direct.push({ url, positionSec }),
    log: (message) => logs.push(message),
  });
  return {
    fake,
    element,
    player,
    logs,
    direct,
    get buffer() {
      return element.mediaSource ? element.mediaSource.sourceBuffers[0] : undefined;
    },
    get mediaSource() {
      return fake.FakeMediaSource.instances[0];
    },
  };
}

function startCsOf(request) {
  return Number(new URL(request.url).searchParams.get('startCs') || 0);
}

// Answers request `index` and lets the player append what it received.
async function serve(fake, index, { status = 200, contentType = 'video/mp4', head = FRAGMENTED_HEAD, chunks = [], end = false } = {}) {
  await flush();
  const stream = fake.requests[index].respond(status, { contentType });
  if (status === 200) {
    if (head) {
      stream.push(head);
    }
    stream.push(...chunks);
    if (end) {
      stream.end();
    }
  }
  await flush();
  return stream;
}

function ranges(buffer) {
  const held = [];
  for (let index = 0; index < buffer.buffered.length; index += 1) {
    held.push([buffer.buffered.start(index), buffer.buffered.end(index)]);
  }
  return held;
}

test('the first window starts at the base, on a source that never changes', async () => {
  const t = startPlayer({ baseSec: 12.34 });
  await flush();

  assert.equal(t.fake.requests.length, 1);
  assert.equal(startCsOf(t.fake.requests[0]), 1234);
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 5)] });

  assert.equal(t.buffer.type, 'video/mp4; codecs="avc1.64000d,mp4a.40.2"');
  assert.deepEqual(t.mediaSource.durations, [90]);
  assert.deepEqual(ranges(t.buffer), [[12.34, 17.34]]);
  assert.deepEqual(t.element.srcHistory, [t.player.objectUrl]);
  assert.match(t.player.objectUrl, /^blob:/);
});

test('a seek outside what was received fetches a window there and keeps the source', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });

  t.player.seek(60);
  await flush();

  assert.equal(t.fake.requests.length, 2);
  assert.equal(startCsOf(t.fake.requests[1]), 6000);
  assert.equal(t.element.currentTime, 60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 5)] });

  assert.deepEqual(ranges(t.buffer), [[0, 10], [60, 65]]);
  assert.equal(t.buffer.timestampOffset, 60);
  assert.ok(t.buffer.aborts >= 2, 'each window resets what the previous one left half parsed');
  assert.deepEqual(t.element.srcHistory, [t.player.objectUrl], 'the picture stays: no new source');
});

test('the window left behind by a seek is stopped', async () => {
  const t = startPlayer();
  const first = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });

  t.player.seek(60);
  await flush();
  first.push(mediaChunk(10, 11));
  await flush();

  assert.equal(t.fake.requests[0].aborted, true);
  assert.deepEqual(ranges(t.buffer), [[0, 10]], 'nothing of the old window is appended after the seek');
});

test('a seek back to a received position plays it without fetching it again', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 5)] });

  t.player.seek(5);
  await flush();

  assert.equal(t.element.currentTime, 5);
  const later = t.fake.requests.slice(2);
  assert.deepEqual(
    later.map(startCsOf),
    [1000],
    'only what follows the received part is fetched, from where it stops',
  );
  assert.equal(t.fake.requests[1].aborted, true, 'the window the position left is stopped');
});

test('a seek inside the window being fetched needs no request', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 5)] });

  t.player.seek(62);
  await flush();

  assert.equal(t.fake.requests.length, 2);
  assert.equal(t.element.currentTime, 62);
});

test('a position the browser dropped to make room is fetched again', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 30)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });

  // The browser forgot the beginning, the farthest from the playback position.
  t.buffer.evict(0, 20);
  t.player.seek(5);
  await flush();

  assert.equal(startCsOf(t.fake.requests[t.fake.requests.length - 1]), 500);
  assert.equal(t.element.currentTime, 5);
});

test('without room, the range farthest from the position is dropped before appending', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 20)] });
  t.player.seek(60);
  await flush();
  t.buffer.capacitySec = 25;

  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });

  assert.deepEqual(t.buffer.removals, [[0, 20]]);
  assert.deepEqual(ranges(t.buffer), [[60, 70]]);
});

test('without room and nothing else to drop, only what lies well behind the position goes', async () => {
  const t = startPlayer();
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 40)] });
  t.element.currentTime = 30;
  t.buffer.capacitySec = 40;

  stream.push(mediaChunk(40, 45));
  await flush();

  assert.deepEqual(t.buffer.removals, [[0, 25]]);
  assert.deepEqual(ranges(t.buffer), [[25, 45]]);
});

test('without room at all, the append waits for the playback to move on', async () => {
  const t = startPlayer();
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.element.currentTime = 2;
  t.buffer.capacitySec = 10;

  stream.push(mediaChunk(10, 12));
  await flush();
  assert.deepEqual(t.buffer.removals, []);
  assert.ok(t.fake.timers.some((timer) => timer.delayMs === 1000 && !timer.cleared));

  t.element.currentTime = 9;
  t.fake.runTimers(1000);
  await flush();
  assert.deepEqual(t.buffer.removals, [[0, 4]]);
  assert.deepEqual(ranges(t.buffer), [[4, 12]]);
});

test('a refused window is retried, then the stream plays from its start', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);

  for (let attempt = 1; attempt <= 5; attempt += 1) {
    await serve(t.fake, attempt, { status: 503 });
    assert.equal(t.fake.requests.length, attempt + 1, 'the retry waits for its delay');
    t.fake.runTimers(1000);
    await flush();
    assert.equal(startCsOf(t.fake.requests[attempt + 1]), 6000, `retry ${attempt} asks the same window`);
  }
  await serve(t.fake, 6, { status: 503 });

  assert.equal(t.player.fallback, true);
  assert.ok(t.logs.some((line) => /refused \(HTTP 503\): retry 5/.test(line)), t.logs.join('\n'));
  assert.ok(t.fake.requests.slice(1, 7).every((request) => request.body.cancelled), 'refused bodies are released');
  assert.equal(t.fake.requests.length, 8);
  assert.equal(t.fake.requests[7].url, MEDIA_URL, 'the stream from its start, without startCs');
  assert.ok(t.logs.some((line) => /playing from the start/.test(line)));
  assert.deepEqual(t.element.srcHistory, [t.player.objectUrl]);
});

test('a seek clears the retry of a window it no longer needs', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { status: 503 });

  t.player.seek(5);
  await flush();
  assert.ok(
    t.fake.timers.every((timer) => timer.cleared),
    'no retry stays scheduled for the window left behind',
  );
  t.fake.runTimers(1000);
  await flush();

  assert.deepEqual(t.fake.requests.slice(2).map(startCsOf), [1000]);
});

test('a window refused with any other answer than its end is retried', async () => {
  // As the element did with each window before the player: a missing media
  // or a server error may not last.
  for (const status of [404, 500]) {
    const t = startPlayer();
    await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
    t.player.seek(60);
    await serve(t.fake, 1, { status });

    assert.deepEqual(t.logs, [`progressive window 6000 refused (HTTP ${status}): retry 1`]);
    assert.equal(t.fake.requests[1].body.cancelled, true);
    assert.equal(t.mediaSource.endOfStreamErrors.length, 0, `${status}: not failed yet`);
    t.fake.runTimers(1000);
    await flush();
    assert.equal(startCsOf(t.fake.requests[2]), 6000, `${status}`);
  }
});

test('an address the server refuses makes the element fail at once', async () => {
  // A signed address refused (expired or invalid) is never accepted again,
  // from any position: a new one only comes with a new play.
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { status: 403 });

  assert.deepEqual(t.logs, ['progressive stream failed: HTTP 403, address refused']);
  assert.equal(t.fake.requests[1].body.cancelled, true);
  assert.deepEqual(t.mediaSource.endOfStreamErrors, ['network']);
  t.fake.runTimers(1000);
  await flush();
  assert.equal(t.fake.requests.length, 2, 'no retry, no stream from the start');
});

test('a window that reaches the end of the media ends the stream', async () => {
  const t = startPlayer({ durationSec: 10 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 9.6)], end: true });

  assert.equal(t.mediaSource.endOfStreamCalls, 1);
  assert.deepEqual(t.mediaSource.refusedCalls, [], 'a stream already ended is not ended again');
  assert.equal(t.fake.requests.length, 1);
});

test('a window that stops early is followed by one where it stopped', async () => {
  const t = startPlayer({ durationSec: 90 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 30)], end: true });

  assert.equal(t.mediaSource.endOfStreamCalls, 0);
  assert.equal(t.fake.requests.length, 1, 'thirty seconds ahead: the next window waits');

  t.element.time = 15;
  t.element.dispatch('timeupdate');
  await flush();

  assert.deepEqual(t.fake.requests.slice(1).map(startCsOf), [3000]);
});

test('a stream ended at the end reopens for a window before it, and is not ended over a gap', async () => {
  const t = startPlayer({ durationSec: 90 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(80);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 9.8)], end: true });
  assert.equal(t.mediaSource.endOfStreamCalls, 1, 'nothing is missing from 80 to the end');

  t.player.seek(5);
  await flush();
  const continuation = t.fake.requests.length - 1;
  assert.equal(startCsOf(t.fake.requests[continuation]), 1000);
  await serve(t.fake, continuation, { chunks: [mediaChunk(0, 10)], end: true });

  assert.equal(t.mediaSource.readyState, 'open', 'the next window reopened the stream');
  assert.equal(t.mediaSource.endOfStreamCalls, 1, 'a gap lies between 20 and 80');
  assert.equal(startCsOf(t.fake.requests[t.fake.requests.length - 1]), 2000);
});

test('a header alone does not count as received media', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [], end: true });

  assert.equal(t.fake.requests.length, 1, 'no immediate new request');
  assert.ok(t.fake.timers.some((timer) => timer.delayMs === 1000 && !timer.cleared));
  assert.ok(t.logs.some((line) => /refused \(empty\)/.test(line)));
});

test('a position past the end of the media ends the stream', async () => {
  const t = startPlayer({ durationSec: 90 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(95);
  await serve(t.fake, 1, { status: 416 });

  assert.equal(t.mediaSource.endOfStreamCalls, 1);
  assert.equal(t.fake.requests[1].body.cancelled, true);
  assert.equal(t.fake.requests.length, 2);
});

test('a window reaching data received earlier gives way to one after that data', async () => {
  const t = startPlayer({ durationSec: 120 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 30)] });
  t.player.seek(20);
  await flush();
  const window = t.fake.requests.length - 1;
  assert.equal(startCsOf(t.fake.requests[window]), 2000);

  const stream = await serve(t.fake, window, { chunks: [mediaChunk(0, 39)] });
  stream.push(mediaChunk(39, 41));
  await flush();

  assert.deepEqual(ranges(t.buffer), [[0, 10], [20, 90]]);
  assert.equal(t.fake.requests[window].aborted, true, 'it would fetch what is received');
  assert.equal(t.fake.requests.length, window + 1, 'seventy seconds ahead: the next window waits');

  t.element.time = 75;
  t.element.dispatch('timeupdate');
  await flush();

  assert.deepEqual(t.fake.requests.slice(window + 1).map(startCsOf), [9000]);
});

test('the complete file of a media whose ingestion ended is played directly', async () => {
  const t = startPlayer({ baseSec: 0 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(40);
  await serve(t.fake, 1, { head: PLAIN_HEAD });

  assert.deepEqual(t.direct, [{ url: MEDIA_URL, positionSec: 40 }]);
  assert.deepEqual(t.fake.revoked, [t.player.objectUrl]);
  // The element now plays the file: the stream it leaves is released once.
  t.element.src = MEDIA_URL;
  await flush();
  assert.deepEqual(t.fake.revoked, [t.player.objectUrl]);
  t.player.seek(50);
  await flush();
  assert.equal(t.fake.requests.length, 2, 'the player is gone');
});

test('a MP3 stream is appended as MPEG audio', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { contentType: 'audio/mpeg', head: null, chunks: [mediaChunk(0, 4)] });

  assert.equal(t.buffer.type, 'audio/mpeg');
  assert.deepEqual(ranges(t.buffer), [[0, 4]]);
});

test('releasing the element stops the stream', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });

  t.element.removeAttribute('src');
  await flush();
  t.player.seek(60);
  await flush();

  assert.ok(t.fake.revoked.includes(t.player.objectUrl));
  assert.equal(t.fake.requests.length, 1);
});

test('the start position is applied once the metadata is known', async () => {
  const t = startPlayer({ baseSec: 12.34 });
  // The element reset its position while it loaded the source.
  t.element.time = 0;

  await serve(t.fake, 0, { chunks: [mediaChunk(0, 5)] });

  assert.equal(t.element.readyState, 1);
  assert.equal(t.element.currentTime, 12.34);
});

test('a stall with nothing being fetched asks again for the position', async () => {
  const t = startPlayer({ durationSec: 90 });
  // Thirty seconds ahead of the position: nothing more is fetched for now.
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 30)], end: true });
  assert.equal(t.fake.requests.length, 1);

  // The playback moved without the player (a seek of the element itself).
  t.element.currentTime = 60;
  t.element.dispatch('waiting');
  await flush();

  assert.equal(t.fake.requests.length, 2);
  assert.equal(startCsOf(t.fake.requests[1]), 6000);
});

test('without Media Source Extensions there is no player', () => {
  const fake = createFakeEnv();
  const element = new FakeMediaElement(fake);
  const player = createProgressivePlayer({
    element,
    url: MEDIA_URL,
    baseSec: 0,
    env: { ...fake.env, MediaSource: undefined },
  });
  assert.equal(player, null);
  assert.deepEqual(element.srcHistory, []);
});

// The fragmented header with its video sample entry renamed: a codec the
// player does not know.
function withVideoEntry(type) {
  const head = FRAGMENTED_HEAD.slice();
  const text = new TextDecoder('latin1').decode(head);
  const entry = text.indexOf('avc1', text.indexOf('stsd'));
  head.set(new TextEncoder().encode(type), entry);
  return head;
}

function noListenerLeft(buffer) {
  return buffer.listenerCount('updateend') === 0 && buffer.listenerCount('error') === 0;
}

test('a header split over several reads is put together', async () => {
  const t = startPlayer();
  await flush();
  const stream = t.fake.requests[0].respond(200);
  stream.push(FRAGMENTED_HEAD.subarray(0, 300));
  await flush();
  assert.equal(t.buffer, undefined, 'no buffer before the codecs are known');

  stream.push(FRAGMENTED_HEAD.subarray(300), mediaChunk(0, 4));
  await flush();

  assert.equal(t.buffer.type, 'video/mp4; codecs="avc1.64000d,mp4a.40.2"');
  assert.equal(t.buffer.appends[0].bytes.length, FRAGMENTED_HEAD.length);
  assert.deepEqual(ranges(t.buffer), [[0, 4]]);
});

test('an unknown codec stops the stream without handing it over', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { head: withVideoEntry('ac-3'), chunks: [mediaChunk(0, 4)] });

  assert.equal(t.buffer, undefined);
  assert.deepEqual(t.direct, []);
  assert.deepEqual(t.logs, ['progressive stream failed: unsupported codecs']);
  assert.equal(t.fake.requests.length, 1);
});

test('a codec the browser cannot play stops the stream', async () => {
  const t = startPlayer({ supported: false });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 4)] });

  assert.equal(t.buffer, undefined);
  assert.deepEqual(t.logs, ['progressive stream failed: unsupported type video/mp4; codecs="avc1.64000d,mp4a.40.2"']);
  assert.equal(t.fake.requests.length, 1);
});

test('bytes the browser cannot parse stop and release the stream', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 4), mediaChunk(4, 8, { broken: true }), mediaChunk(8, 12)] });

  assert.deepEqual(ranges(t.buffer), [[0, 4]]);
  assert.deepEqual(t.logs, ['progressive stream failed: append failed']);
  assert.equal(t.fake.requests[0].aborted, true, 'the download stops with it');
  assert.equal(t.fake.requests.length, 1, 'a stream that cannot be read is not fetched again');
  assert.ok(noListenerLeft(t.buffer));
});

test('a buffer that refuses bytes for another reason than room stops the stream', async () => {
  const t = startPlayer();
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 4)] });
  t.mediaSource.readyState = 'closed';

  stream.push(mediaChunk(4, 8));
  await flush();

  assert.deepEqual(t.logs, ['progressive stream failed: InvalidStateError: append']);
  assert.equal(t.fake.timers.length, 0, 'no wait for room');
});

test('appends and removals leave no listener behind', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 20)] });
  t.player.seek(60);
  await flush();
  t.buffer.capacitySec = 25;
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });

  assert.deepEqual(t.buffer.removals, [[0, 20]]);
  assert.ok(noListenerLeft(t.buffer));
});

test('without room, the range farthest ahead goes before a nearer one behind', async () => {
  const t = startPlayer({ durationSec: 200 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(30);
  const stream = await serve(t.fake, 2, { chunks: [mediaChunk(0, 5)] });
  // Held: [0,10] 20 s behind, [30,35] played, [60,70] 30 s ahead.
  t.buffer.capacitySec = 25;

  stream.push(mediaChunk(5, 10));
  await flush();

  assert.deepEqual(t.buffer.removals, [[60, 70]]);
  assert.deepEqual(ranges(t.buffer), [[0, 10], [30, 40]]);
});

test('without room, the range farthest behind goes before a nearer one ahead', async () => {
  const t = startPlayer({ durationSec: 200 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(100);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  const stream = await serve(t.fake, 2, { chunks: [mediaChunk(0, 5)] });
  // Held: [0,10] 50 s behind, [60,65] played, [100,110] 35 s ahead.
  t.buffer.capacitySec = 25;

  stream.push(mediaChunk(5, 10));
  await flush();

  assert.deepEqual(t.buffer.removals, [[0, 10]]);
  assert.deepEqual(ranges(t.buffer), [[60, 70], [100, 110]]);
});

test('without room, the five seconds behind the position are kept', async () => {
  const t = startPlayer();
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.element.currentTime = 5;
  t.buffer.capacitySec = 10;

  stream.push(mediaChunk(10, 12));
  await flush();

  assert.deepEqual(t.buffer.removals, []);
  assert.deepEqual(t.logs, []);
  assert.ok(t.fake.timers.some((timer) => timer.delayMs === 1000 && !timer.cleared));
});

test('bytes waiting for room are dropped when the window stopped meanwhile', async () => {
  const t = startPlayer();
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.buffer.capacitySec = 10;
  stream.push(mediaChunk(10, 12));
  await flush();
  t.player.seek(60);
  await flush();

  t.fake.runTimers(1000);
  await flush();

  assert.deepEqual(ranges(t.buffer), [[0, 10]], 'nothing of the stopped window is appended');
});

test('releasing the element cancels a wait for room', async () => {
  const t = startPlayer();
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.buffer.capacitySec = 10;
  stream.push(mediaChunk(10, 12));
  await flush();

  t.element.removeAttribute('src');

  assert.ok(t.fake.timers.length > 0);
  assert.ok(t.fake.timers.every((timer) => timer.cleared));
});

test('releasing the element while bytes are appended fetches nothing more', async () => {
  const t = startPlayer();
  await flush();
  const stream = t.fake.requests[0].respond(200);
  stream.push(FRAGMENTED_HEAD);
  await flush();
  const append = t.buffer.appendBuffer.bind(t.buffer);
  t.buffer.appendBuffer = (bytes) => {
    append(bytes);
    t.element.removeAttribute('src');
  };

  stream.push(mediaChunk(0, 4));
  await flush();

  assert.equal(t.fake.requests.length, 1);
  assert.deepEqual(t.logs, []);
});

test('a seek while the source opens drops the window it replaced', async () => {
  const t = startPlayer({ holdOpen: true });
  await flush();
  const first = t.fake.requests[0].respond(200);
  first.push(FRAGMENTED_HEAD, mediaChunk(0, 4));
  await flush();
  t.player.seek(60);
  await flush();
  t.element.mediaSource.open();
  await flush();
  assert.equal(t.buffer, undefined, 'the stopped window created nothing');

  await serve(t.fake, 1, { chunks: [mediaChunk(0, 4)] });

  assert.deepEqual(t.buffer.offsets, [60]);
  assert.deepEqual(ranges(t.buffer), [[60, 64]]);
});

test('a window stopped inside a fragment does not keep the next one from starting', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 4, { partial: true })] });

  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 4)] });

  assert.deepEqual(ranges(t.buffer), [[0, 4], [60, 64]]);
});

test('a stream from the start refused every time gives up', async () => {
  const t = startPlayer();
  for (let attempt = 0; attempt <= 5; attempt += 1) {
    await serve(t.fake, attempt, { status: 503 });
    t.fake.runTimers(1000);
  }
  await flush();

  assert.equal(t.player.fallback, false);
  assert.equal(t.fake.requests.length, 6);
  assert.equal(t.logs[t.logs.length - 1], 'progressive stream unavailable (HTTP 503)');
});

test('a network failure is retried', async () => {
  const t = startPlayer();
  await flush();

  t.fake.requests[0].failNetwork();
  await flush();

  assert.deepEqual(t.logs, ['progressive window 0 refused (network): retry 1']);
  t.fake.runTimers(1000);
  await flush();
  assert.equal(t.fake.requests.length, 2);
});

test('a stream cut before any media is retried', async () => {
  const t = startPlayer({ baseSec: 30 });
  const stream = await serve(t.fake, 0);

  stream.fail(new TypeError('network'));
  await flush();

  assert.deepEqual(t.logs, ['progressive window 3000 refused (read): retry 1']);
  t.fake.runTimers(1000);
  await flush();
  assert.equal(startCsOf(t.fake.requests[1]), 3000);
});

test('a stream cut after some media goes on where it stopped', async () => {
  const t = startPlayer({ baseSec: 30 });
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });

  stream.fail(new TypeError('network'));
  await flush();

  assert.deepEqual(t.logs, []);
  assert.equal(t.fake.timers.length, 0, 'no retry delay');
  assert.equal(t.fake.requests.length, 2);
  assert.equal(startCsOf(t.fake.requests[1]), 4000);
  assert.deepEqual(ranges(t.buffer), [[30, 40]]);
});

test('a start past the end of the media fetches nothing more', async () => {
  const t = startPlayer({ baseSec: 95 });
  await serve(t.fake, 0, { status: 416 });

  assert.equal(t.fake.requests.length, 1);
  assert.equal(t.fake.requests[0].body.cancelled, true);
  assert.equal(t.mediaSource.endOfStreamCalls, 0, 'there is no buffer to end');
});

test('a window aborted before its answer is not retried', async () => {
  const t = startPlayer();
  await flush();

  t.player.seek(60);
  await flush();

  assert.equal(t.fake.requests[0].aborted, true);
  assert.deepEqual(t.logs, []);
  assert.equal(t.fake.timers.length, 0);
});

test('data reaching the length of the media ends the stream', async () => {
  const t = startPlayer({ durationSec: 90 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 89.9)] });

  assert.equal(t.fake.requests[0].aborted, true, 'nothing is left to fetch');
  assert.equal(t.mediaSource.endOfStreamCalls, 1);
  assert.equal(t.fake.requests.length, 1);
});

test('a position whose data reaches the end stops the window fetching elsewhere', async () => {
  const t = startPlayer({ durationSec: 90 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 30)] });
  t.player.seek(5);
  await flush();
  const continuation = t.fake.requests[2];
  assert.equal(startCsOf(continuation), 1000);

  t.player.seek(70);
  await flush();

  assert.equal(continuation.aborted, true);
  assert.equal(t.fake.requests.length, 3);
});

test('a stream of unknown length ends with its first complete window', async () => {
  for (const durationSec of [null, 0]) {
    const t = startPlayer({ durationSec });
    const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 30)] });
    assert.equal(t.fake.requests[0].aborted, false, `${durationSec}: the window goes on`);
    assert.equal(t.mediaSource.endOfStreamCalls, 0);

    stream.end();
    await flush();

    assert.deepEqual(t.mediaSource.durations, []);
    assert.equal(t.mediaSource.endOfStreamCalls, 1);
    assert.equal(t.fake.requests.length, 1);
  }
});

test('a window stopping one and a half seconds before the length reached the end', async () => {
  const atLimit = startPlayer({ durationSec: 10 });
  await serve(atLimit.fake, 0, { chunks: [mediaChunk(0, 8.5)], end: true });
  assert.equal(atLimit.mediaSource.endOfStreamCalls, 1);
  assert.equal(atLimit.fake.requests.length, 1);

  const before = startPlayer({ durationSec: 10 });
  await serve(before.fake, 0, { chunks: [mediaChunk(0, 8.25)], end: true });
  assert.equal(before.mediaSource.endOfStreamCalls, 0);
  assert.equal(startCsOf(before.fake.requests[1]), 825);
});

test('data an eighth of a second short of the end reaches it', async () => {
  // The media ends at 19.5 s; the browser then dropped its last moments.
  const reaches = startPlayer({ baseSec: 15, durationSec: 20 });
  await serve(reaches.fake, 0, { chunks: [mediaChunk(0, 4.5)], end: true });
  assert.equal(reaches.mediaSource.endOfStreamCalls, 1);
  reaches.buffer.evict(19.375, 19.5);
  reaches.player.seek(5);
  await serve(reaches.fake, 1, { chunks: [mediaChunk(0, 1)] });

  reaches.player.seek(16);
  await flush();

  assert.equal(reaches.mediaSource.endOfStreamCalls, 2);
  assert.equal(reaches.fake.requests.length, 2);

  const short = startPlayer({ baseSec: 15, durationSec: 20 });
  await serve(short.fake, 0, { chunks: [mediaChunk(0, 4.5)], end: true });
  short.buffer.evict(19.25, 19.5);
  short.player.seek(5);
  await serve(short.fake, 1, { chunks: [mediaChunk(0, 1)] });

  short.player.seek(16);
  await flush();

  assert.equal(short.mediaSource.endOfStreamCalls, 1);
  assert.equal(startCsOf(short.fake.requests[2]), 1925);
});

test('a seek once the metadata is known follows the playback afterwards', async () => {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });

  // The playback is back at the start, without a seek through the player.
  t.element.currentTime = 1;
  t.element.dispatch('waiting');
  await flush();

  assert.equal(startCsOf(t.fake.requests[t.fake.requests.length - 1]), 1000);
});

test('the start position is not sought again when the element is already there', async () => {
  const t = startPlayer({ baseSec: 12.34 });
  t.element.time = 12.34;

  await serve(t.fake, 0, { chunks: [mediaChunk(0, 5)] });

  assert.deepEqual(t.element.seeks, []);
});

test('a released player ignores the events of its element', async () => {
  const t = startPlayer();
  t.player.seek(40);
  t.player.destroy();
  t.element.time = 0;

  t.element.dispatch('waiting');
  t.element.dispatch('timeupdate');
  t.element.loadMetadata();
  await flush();

  assert.equal(t.fake.requests.length, 2);
  assert.ok(t.fake.requests.every((request) => request.aborted));
  assert.equal(t.element.currentTime, 0);
  t.player.destroy();
  assert.deepEqual(t.fake.revoked, [t.player.objectUrl], 'released once');
});

test('the stream from its start goes on past the data it already holds', async () => {
  const t = startPlayer({ durationSec: 20 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(15);
  for (let attempt = 1; attempt <= 6; attempt += 1) {
    await serve(t.fake, attempt, { status: 503 });
    t.fake.runTimers(1000);
  }
  await flush();
  assert.equal(t.fake.requests.length, 8);
  assert.equal(startCsOf(t.fake.requests[7]), 0);

  await serve(t.fake, 7, { chunks: [mediaChunk(0, 5), mediaChunk(5, 20)] });

  assert.equal(t.fake.requests.length, 8, 'the same stream brings everything');
  assert.deepEqual(ranges(t.buffer), [[0, 20]]);
  assert.equal(t.mediaSource.endOfStreamCalls, 1);
});

test('an answer for a window left behind changes nothing', async () => {
  for (const status of [403, 416]) {
    const t = startPlayer();
    await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
    t.player.seek(60);
    await flush();

    // The answer arrives as the position moves on.
    t.fake.requests[1].respond(status);
    t.player.seek(30);
    await serve(t.fake, 2, { chunks: [mediaChunk(0, 5)] });

    assert.equal(t.fake.requests[2].aborted, false, `${status}`);
    assert.deepEqual(ranges(t.buffer), [[0, 10], [30, 35]]);
    assert.deepEqual(t.logs, []);
    assert.equal(t.mediaSource.endOfStreamCalls, 0);
  }
});

test('the stream from its start that stops early is not taken for a refusal', async () => {
  const t = startPlayer({ durationSec: 40 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(15);
  for (let attempt = 1; attempt <= 6; attempt += 1) {
    await serve(t.fake, attempt, { status: 503 });
    t.fake.runTimers(1000);
  }
  await flush();

  await serve(t.fake, 7, { chunks: [mediaChunk(0, 5), mediaChunk(5, 20)], end: true });

  assert.equal(t.logs[t.logs.length - 1], 'progressive window unavailable: playing from the start');
  assert.equal(t.fake.timers.filter((timer) => !timer.ran && !timer.cleared).length, 0);
  assert.equal(startCsOf(t.fake.requests[8]), 0, 'only the stream from its start is fetched');
});

// Streams `bytes` as the answer of request `index`, in chunks of `size` bytes.
async function serveBytes(fake, index, bytes, { size = 1000, end = true } = {}) {
  await flush();
  const stream = fake.requests[index].respond(200);
  for (let at = 0; at < bytes.length; at += size) {
    stream.push(bytes.subarray(at, at + size));
    await flush();
  }
  if (end) {
    stream.end();
  }
  await flush();
  return stream;
}

const PICTURE = 1;
const SOUND = 2;

function near(actual, expected, label) {
  assert.ok(Math.abs(actual - expected) < 0.001, `${label}: ${actual} instead of ${expected}`);
}

test('a sound that starts late plays in time with its picture', async () => {
  const t = startPlayer({ durationSec: 3, parseMp4: true });
  // Small chunks: some end inside a fragment, some hold nothing else.
  await serveBytes(t.fake, 0, SOUND_LATE_WINDOW, { size: 64 });

  // Where ffprobe starts it (see mp4-timeline.test.mjs).
  near(t.buffer.rangesOfTrack(SOUND)[0][0], 0.90356, 'sound');
  near(t.buffer.rangesOfTrack(PICTURE)[0][0], 0, 'picture');
  assert.deepEqual(t.logs, []);
  assert.equal(t.fake.requests.length, 1);
  assert.equal(t.mediaSource.endOfStreamCalls, 1, 'the window brought the whole media');
  // A chunk holding only the start of a fragment waits for the rest: nothing
  // is appended.
  assert.ok(t.buffer.appends.every((append) => append.bytes.length > 0));
});

test('a window whose picture starts late is not taken for a refusal', async () => {
  const t = startPlayer({ durationSec: 3, parseMp4: true });
  await serveBytes(t.fake, 0, PICTURE_LATE_WINDOW);

  near(t.buffer.rangesOfTrack(PICTURE)[0][0], 0.5, 'picture');
  assert.deepEqual(t.logs, []);
  assert.equal(t.fake.requests.length, 1);
  assert.equal(t.mediaSource.endOfStreamCalls, 1, 'nothing is missing from the start to the end');
});

test('a window entered between two frames feeds its position', async () => {
  const t = startPlayer({ baseSec: 0.34, durationSec: 10, parseMp4: true });
  await serveBytes(t.fake, 0, SEEK_WINDOW, { size: 777, end: false });

  near(t.buffer.rangesOfTrack(PICTURE)[0][0], 0.34 + 1 / 30, 'picture');
  assert.equal(t.fake.requests.length, 1, 'the window is kept');
  assert.equal(t.fake.requests[0].aborted, false);
  assert.deepEqual(t.logs, []);
});

test('a window whose media begins after its start is not taken for a refusal', async () => {
  const t = startPlayer({ durationSec: 20 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0.0667, 10), mediaChunk(10, 20)], end: true });

  assert.deepEqual(t.logs, []);
  assert.equal(t.fake.requests.length, 1);
  assert.equal(t.mediaSource.endOfStreamCalls, 1, 'nothing is missing from the start to the end');
});

test('a position before the media of its window moves to where the media begins', async () => {
  // A window entered at 1 s whose tracks both begin at 2.5 s (a picture that
  // starts late, an entry on a keyframe): Chromium waits at 1 s for ever
  // instead of playing from 2.5 s.
  const t = startPlayer({ baseSec: 1, durationSec: 30, Element: WaitingMediaElement });
  await serve(t.fake, 0, { chunks: [mediaChunk(1.5, 10)] });

  assert.equal(t.element.currentTime, 2.5);
  assert.equal(t.element.readyState, 4, 'the element plays');
  assert.equal(t.fake.requests.length, 1, 'nothing is fetched again');
});

test('a seek into a part without media goes to where the media begins', async () => {
  const t = startPlayer({ durationSec: 60, Element: WaitingMediaElement });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(30);
  await serve(t.fake, 1, { chunks: [mediaChunk(1.5, 10)] });
  t.player.seek(5);
  await flush();

  // Chromium tells it waits only later: the position asked moves at once.
  t.player.seek(30.5);

  assert.equal(t.element.seeks.at(-1), 31.5);
  assert.equal(t.element.seeks.includes(30.5), false);
  // A position past the gap, never received, stays where it is.
  t.player.seek(50);
  assert.equal(t.element.seeks.at(-1), 50);
});

test('a part without media that a later window fills is played, not skipped', async () => {
  const t = startPlayer({ durationSec: 60, Element: WaitingMediaElement });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(30);
  await serve(t.fake, 1, { chunks: [mediaChunk(1.5, 10)] });
  // The stream from 29 brings media where the window at 30 had none.
  t.player.seek(29);
  await serve(t.fake, 2, { chunks: [mediaChunk(0, 6)] });

  t.player.seek(30.5);

  assert.equal(t.element.seeks.at(-1), 30.5);
  assert.equal(t.element.readyState, 4);
});

test('a playback that crosses a part without media is left to the browser', async () => {
  // Chromium plays a short part without media (a frame) without waiting.
  const t = startPlayer({ durationSec: 60 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(30);
  await serve(t.fake, 1, { chunks: [mediaChunk(0.04, 10)] });
  const seeks = t.element.seeks.length;
  // It can play on (`HAVE_FUTURE_DATA`).
  t.element.readyState = 3;

  t.element.time = 30.02;
  t.element.dispatch('timeupdate');
  await flush();

  assert.equal(t.element.seeks.length, seeks);
});

test('a part missing inside a window is fetched again', async () => {
  // Between two appends, and inside one.
  for (const chunks of [[mediaChunk(0, 5), mediaChunk(6, 20)], [mediaChunk(0, 5, { more: [[6, 20]] })]]) {
    const t = startPlayer({ durationSec: 90 });
    await serve(t.fake, 0, { chunks });

    // The playback would stop at 5: a window fills what follows.
    assert.equal(t.fake.requests[0].aborted, true);
    assert.deepEqual(t.fake.requests.slice(1).map(startCsOf), [500]);
  }
});

test('a position inside a part missing from a window is not taken for received', async () => {
  const t = startPlayer({ durationSec: 90 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 5), mediaChunk(6, 20)] });
  t.player.seek(60);
  await serve(t.fake, 2, { chunks: [mediaChunk(0, 10)] });

  t.player.seek(5.5);
  await flush();

  assert.deepEqual(t.fake.requests.map(startCsOf), [0, 500, 6000, 550]);
});

test('a cut stream of unknown length goes on where it stopped, without ending', async () => {
  const t = startPlayer({ durationSec: null });
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });

  stream.fail(new TypeError('network'));
  await flush();

  assert.equal(t.mediaSource.endOfStreamCalls, 0, 'a cut is not the end of the media');
  assert.deepEqual(t.fake.requests.map(startCsOf), [0, 1000]);
  assert.deepEqual(t.logs, []);
});

test('a stream that cannot be played makes the element fail', async () => {
  const codec = startPlayer();
  await serve(codec.fake, 0, { head: withVideoEntry('ac-3'), chunks: [mediaChunk(0, 4)] });
  assert.deepEqual(codec.mediaSource.endOfStreamErrors, ['decode']);
  assert.notEqual(codec.element.error, null, 'the element reports it, and its spinner goes');

  const type = startPlayer({ supported: false });
  await serve(type.fake, 0, { chunks: [mediaChunk(0, 4)] });
  assert.deepEqual(type.mediaSource.endOfStreamErrors, ['decode']);

  const refused = startPlayer();
  for (let attempt = 0; attempt <= 5; attempt += 1) {
    await serve(refused.fake, attempt, { status: 404 });
    refused.fake.runTimers(1000);
  }
  await flush();
  assert.equal(refused.logs[refused.logs.length - 1], 'progressive stream unavailable (HTTP 404)');
  assert.deepEqual(refused.mediaSource.endOfStreamErrors, ['network']);
  assert.notEqual(refused.element.error, null);
});

test('a media that starts past its end makes the element fail', async () => {
  const t = startPlayer({ baseSec: 95, durationSec: 90 });
  await serve(t.fake, 0, { status: 416 });

  assert.deepEqual(unhandled.splice(0), []);
  assert.deepEqual(t.logs, ['progressive stream starts past its end']);
  assert.deepEqual(t.mediaSource.endOfStreamErrors, ['network'], 'nothing to play: it does not wait forever');
  assert.equal(t.fake.requests.length, 1);
});

test('a failure before the source opens is reported once it opens', async () => {
  const t = startPlayer({ holdOpen: true });
  for (let attempt = 0; attempt <= 5; attempt += 1) {
    await serve(t.fake, attempt, { status: 500 });
    t.fake.runTimers(1000);
  }
  await flush();
  assert.deepEqual(t.mediaSource.endOfStreamErrors, []);

  t.element.mediaSource.open();
  await flush();

  assert.deepEqual(t.mediaSource.endOfStreamErrors, ['network']);
});

// The position 5 is in memory; the window after it is refused until the
// stream from the start comes back as the complete file: the media became
// ready meanwhile (R3 of the review).
async function completeWhileInMemory() {
  const t = startPlayer();
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(60);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(5);
  await flush();
  for (let attempt = 2; attempt <= 7; attempt += 1) {
    await serve(t.fake, attempt, { status: 503 });
    t.fake.runTimers(1000);
  }
  await flush();
  const last = t.fake.requests.length - 1;
  assert.equal(startCsOf(t.fake.requests[last]), 0, 'the stream from its start');
  await serve(t.fake, last, { head: PLAIN_HEAD });
  return Object.assign(t, { last });
}

test('a complete file is not loaded while the position is in memory', async () => {
  const t = await completeWhileInMemory();

  assert.deepEqual(t.direct, [], 'the received position plays from memory');
  assert.deepEqual(t.element.srcHistory, [t.player.objectUrl], 'the source, and the picture, stay');
  assert.equal(t.fake.requests[t.last].body.cancelled, true);

  // The playback reaches the end of what was received (a quarter of a second
  // before it): the file takes over.
  t.element.time = 9.74;
  t.element.dispatch('timeupdate');
  await flush();
  assert.deepEqual(t.direct, []);

  t.element.time = 9.75;
  t.element.dispatch('timeupdate');
  await flush();

  assert.deepEqual(t.direct, [{ url: MEDIA_URL, positionSec: 9.75 }]);
  assert.equal(t.fake.requests.length, t.last + 1, 'no window of a complete media is fetched');
});

test('a complete media received up to its end plays to its end from memory', async () => {
  const t = startPlayer({ durationSec: 30 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(25);
  // An eighth of a second short of the end reaches it.
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 4.875)] });
  t.player.seek(5);
  await flush();
  // What follows 10 reopens the stream, then the media is complete.
  await serve(t.fake, 2, { chunks: [mediaChunk(0, 2)], end: true });
  assert.equal(startCsOf(t.fake.requests[3]), 1200);
  await serve(t.fake, 3, { head: PLAIN_HEAD });
  assert.deepEqual(t.direct, [], 'the position is in memory');
  assert.equal(t.mediaSource.readyState, 'open');

  t.player.seek(29.8);
  await flush();

  assert.deepEqual(t.direct, [], 'nothing is missing up to the end');
  assert.equal(t.mediaSource.readyState, 'ended');
});

test('the last moments of a media are fetched before its stream ends', async () => {
  const t = startPlayer({ durationSec: 30 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });

  // A seek into the last eighth of a second, never received.
  t.player.seek(29.9);
  await flush();

  assert.equal(t.mediaSource.readyState, 'open', 'the end waits for them');
  assert.equal(startCsOf(t.fake.requests[1]), 2990);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 0.1)] });
  assert.equal(t.mediaSource.readyState, 'ended');
});

test('a buffer the browser will not create makes the element fail', async () => {
  const t = startPlayer();
  t.mediaSource.addSourceBuffer = () => {
    throw new Error('NotSupportedError');
  };
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 4)] });

  assert.deepEqual(unhandled.splice(0), []);
  assert.deepEqual(t.logs, ['progressive stream failed: NotSupportedError']);
  assert.deepEqual(t.mediaSource.endOfStreamErrors, ['network']);
});

test('a window stopped while the buffer gets ready for it appends nothing', async () => {
  const t = startPlayer();
  const first = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  // Room is being made when the next window gets its header.
  t.buffer.capacitySec = 10;
  t.element.time = 8;
  t.buffer.holdUpdates = true;
  first.push(mediaChunk(10, 11));
  await flush();
  t.player.seek(60);
  await serve(t.fake, 1);
  const appended = t.buffer.appends.length;

  // That window stops before the buffer is ready for it.
  t.player.seek(100);
  t.buffer.holdUpdates = false;
  t.buffer.release();
  await flush();

  assert.equal(t.buffer.appends.length, appended);
  assert.equal(t.fake.requests[1].aborted, true);
  assert.equal(startCsOf(t.fake.requests[2]), 10000);
});

test('a seek outside memory once the media is complete plays the file there', async () => {
  const t = await completeWhileInMemory();

  t.player.seek(40);
  await flush();

  assert.deepEqual(t.direct, [{ url: MEDIA_URL, positionSec: 40 }]);
  assert.equal(t.fake.requests.length, t.last + 1);
});

test('the complete file is the media from its start, whatever the window', async () => {
  const t = startPlayer({ baseSec: 45, url: `${MEDIA_URL}&startCs=4500` });
  await flush();
  assert.equal(startCsOf(t.fake.requests[0]), 4500);
  await serve(t.fake, 0, { head: PLAIN_HEAD });

  assert.deepEqual(t.direct, [{ url: MEDIA_URL, positionSec: 45 }]);
});

test('a source closed while a window gets ready leaves no error behind', async () => {
  const t = startPlayer();
  const first = await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  // The buffer is full: room is being made when the next window gets its
  // header.
  t.buffer.capacitySec = 10;
  t.element.time = 8;
  t.buffer.holdUpdates = true;
  first.push(mediaChunk(10, 11));
  await flush();
  assert.deepEqual(t.buffer.removals, [[0, 3]]);
  t.player.seek(60);
  await serve(t.fake, 1);

  // The element is released before the buffer is ready for that window.
  t.mediaSource.close();
  t.buffer.release();
  await flush();

  assert.deepEqual(unhandled.splice(0), []);
  assert.deepEqual(t.logs, []);
});

// The position 150 is far from the start; every window there is refused.
async function fallbackTo150() {
  const t = startPlayer({ durationSec: 200 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 10)] });
  t.player.seek(150);
  for (let attempt = 1; attempt <= 6; attempt += 1) {
    await serve(t.fake, attempt, { status: 503 });
    t.fake.runTimers(1000);
  }
  await flush();
  assert.equal(t.player.fallback, true);
  return t;
}

test('the stream from the start that does not reach the position in time plays from the start', async () => {
  const t = await fallbackTo150();
  await serve(t.fake, 7, { chunks: [mediaChunk(0, 40)] });
  assert.equal(t.element.currentTime, 150, 'the picture waits at the position');

  t.fake.runTimers(60000);
  await flush();

  assert.equal(t.element.currentTime, 0);
  assert.equal(t.logs[t.logs.length - 1], 'progressive position not reached in time: playing from the start');
  assert.equal(t.fake.requests[7].aborted, false, 'the stream from its start goes on');
});

test('the stream from the start that reaches the position in time stays there', async () => {
  const t = await fallbackTo150();
  await serve(t.fake, 7, { chunks: [mediaChunk(0, 160)] });

  t.fake.runTimers(60000);
  await flush();

  assert.equal(t.element.currentTime, 150);
  assert.ok(!t.logs.some((line) => /not reached in time/.test(line)));
});

test('a seek during the wait gives the stream from the start its delay again', async () => {
  const t = await fallbackTo150();
  await serve(t.fake, 7, { chunks: [mediaChunk(0, 40)] });
  const before = t.fake.timers.length;

  t.player.seek(120);
  await flush();
  const armed = t.fake.timers.filter((timer) => timer.delayMs === 60000 && !timer.cleared);

  assert.equal(armed.length, 1, 'one delay');
  assert.ok(t.fake.timers.indexOf(armed[0]) >= before, 'from the last seek');
  assert.equal(t.element.currentTime, 120);
});

test('releasing the element cancels the wait of the stream from the start', async () => {
  const t = await fallbackTo150();
  assert.ok(t.fake.timers.some((timer) => timer.delayMs === 60000 && !timer.cleared));

  t.element.removeAttribute('src');
  await flush();

  assert.ok(t.fake.timers.filter((timer) => timer.delayMs === 60000).every((timer) => timer.cleared));
});

// Seen in Chromium: the ranges hold the bytes of an append before the event
// that says it ended; the playback moved in between.
async function appendNotEnded() {
  const t = startPlayer({ durationSec: 90 });
  const stream = await serve(t.fake, 0, { chunks: [mediaChunk(0, 5)] });
  t.buffer.holdUpdateEnd = true;
  stream.push(mediaChunk(5, 6));
  await flush();
  assert.deepEqual(ranges(t.buffer), [[0, 6]]);
  return t;
}

test('the playback moving while an append ends keeps the window feeding it', async () => {
  const t = await appendNotEnded();

  t.element.time = 1;
  t.element.dispatch('timeupdate');
  await flush();
  assert.equal(t.fake.requests.length, 1, 'no window where this one goes on');
  assert.equal(t.fake.requests[0].aborted, false);

  t.buffer.holdUpdateEnd = false;
  t.buffer.release();
  await flush();
  assert.equal(t.fake.requests.length, 1);
  assert.equal(t.fake.requests[0].aborted, false);
});

test('a seek while an append ends is served once it ended', async () => {
  const t = await appendNotEnded();

  t.player.seek(60);
  await flush();
  t.buffer.holdUpdateEnd = false;
  t.buffer.release();
  await flush();

  assert.equal(t.fake.requests[0].aborted, true);
  assert.deepEqual(t.fake.requests.slice(1).map(startCsOf), [6000]);
});

test('what follows the received part is fetched once the playback nears it', async () => {
  const t = startPlayer({ durationSec: 200 });
  await serve(t.fake, 0, { chunks: [mediaChunk(0, 40)] });
  t.player.seek(100);
  await serve(t.fake, 1, { chunks: [mediaChunk(0, 5)] });

  t.player.seek(5);
  await flush();
  assert.equal(t.fake.requests.length, 2, 'thirty-five seconds are in memory: nothing is fetched yet');
  assert.equal(t.fake.requests[1].aborted, true, 'the window the position left is stopped');

  t.element.time = 24.99;
  t.element.dispatch('timeupdate');
  await flush();
  assert.equal(t.fake.requests.length, 2);

  t.element.time = 25;
  t.element.dispatch('timeupdate');
  await flush();
  assert.deepEqual(t.fake.requests.slice(2).map(startCsOf), [4000]);
});
