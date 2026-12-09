/**
 * Player of a progressive media: keeps what it received for the whole play.
 *
 * A progressive stream has no byte ranges, so a `<video src>` on it cannot
 * seek: loading a new window replaced the source, blanked the picture and
 * threw away every byte received. This player fetches the windows itself and
 * appends them to one Media Source buffer, each at its absolute position
 * (`timestampOffset`). The element then never changes source:
 *
 * - a position already received plays at once, without a request;
 * - any other position is fetched as a new window while the element keeps
 *   its last picture (it is only seeking);
 * - when the browser needs room, it drops what lies farthest from the playback
 *   position; a position dropped that way is fetched again when played.
 *
 * A window can be refused for a while (HTTP 503, no free encoder): it is
 * retried, then the stream is fetched from its start, which reaches every
 * position. A complete file (the ingestion ended before the request) cannot
 * be appended: the element is handed over to it (`onDirect`), as for a media
 * that was ready from the start.
 *
 * The DOM and network objects are injected (`env`), so the Node unit tests
 * drive the real player with fakes.
 */

import { sourceBufferType } from './mp4-init.js';
import {
  MEDIA_END_TOLERANCE_SEC,
  bufferedRangeAt,
  nextWindowRetry,
  planFetch,
  windowUrl,
} from './progressive-window.js';

const HAVE_METADATA = 1;
// The play duration is rounded up to the second: a window that stops closer
// than this to it reached the end of the media; farther, its output failed.
const EARLY_END_TOLERANCE_SEC = 1.5;
// When the browser could not make room by itself, the player waits this long
// for the playback to use what lies ahead before appending again.
const QUOTA_RETRY_MS = 1000;
// Seconds kept behind the playback position when nothing else can be dropped.
const KEEP_BEHIND_SEC = 5;

function rangesOf(buffered) {
  const ranges = [];
  for (let index = 0; index < buffered.length; index += 1) {
    ranges.push({ startSec: buffered.start(index), endSec: buffered.end(index) });
  }
  return ranges;
}

function concatBytes(first, second) {
  const joined = new Uint8Array(first.length + second.length);
  joined.set(first, 0);
  joined.set(second, first.length);
  return joined;
}

/**
 * @param {{
 *   element: HTMLMediaElement,
 *   url: string,
 *   baseSec: number,
 *   durationSec?: number | null,
 *   env: {
 *     MediaSource: typeof MediaSource,
 *     URL: { createObjectURL(source: MediaSource): string, revokeObjectURL(url: string): void },
 *     fetch: typeof fetch,
 *     AbortController: typeof AbortController,
 *     setTimeout: (callback: () => void, delayMs: number) => unknown,
 *     clearTimeout: (id: unknown) => void,
 *   },
 *   onDirect: (url: string, positionSec: number) => void,
 *   log: (message: string) => void,
 * }} options `url` is the signed URL of the media (its `startCs` is replaced);
 *   `baseSec` the position it begins at (seconds, at least 0); `durationSec`
 *   the length of the media when known (rounded up to the second).
 * @returns {{ objectUrl: string, seek(positionSec: number): void, destroy(): void } | null}
 *   `null` when Media Source Extensions are unavailable.
 */
export function createProgressivePlayer(options) {
  const { element, url, env, baseSec, onDirect, log } = options;
  if (typeof env.MediaSource !== 'function') {
    return null;
  }
  const durationSec = options.durationSec > 0 ? options.durationSec : Number.POSITIVE_INFINITY;

  const mediaSource = new env.MediaSource();
  const objectUrl = env.URL.createObjectURL(mediaSource);
  let sourceBuffer = null;
  let destroyed = false;
  // Every window was refused: only the stream from its start is fetched.
  let fallback = false;
  // End of the media, once a window reached it.
  let knownEndSec = null;
  const endSec = () => knownEndSec ?? durationSec;
  // Position asked before the element knew its metadata.
  let pendingPositionSec = baseSec;
  // The window being fetched or waiting for its retry:
  // { startCs, frontierSec, controller, retryTimer, attempt }.
  let current = null;
  let quotaTimer = null;
  let chain = Promise.resolve();
  let resolveOpened;
  const opened = new Promise((resolve) => {
    resolveOpened = resolve;
  });

  // SourceBuffer operations never overlap.
  function exclusive(operation) {
    const run = chain.then(operation);
    chain = run.catch(() => {});
    return run;
  }

  function position() {
    return pendingPositionSec ?? element.currentTime;
  }

  function isCurrent(window) {
    return !destroyed && current === window;
  }

  function stopCurrent() {
    if (!current) {
      return;
    }
    current.controller?.abort();
    env.clearTimeout(current.retryTimer);
    current = null;
  }

  function startWindow(startCs, attempt = 0) {
    stopCurrent();
    const window = {
      startCs,
      frontierSec: startCs / 100,
      controller: new env.AbortController(),
      retryTimer: null,
      attempt,
    };
    current = window;
    void runWindow(window);
  }

  function replan() {
    const plan = planFetch({
      buffered: sourceBuffer?.buffered ?? null,
      positionSec: position(),
      endSec: endSec(),
      active: current,
      fallback,
    });
    if (plan.kind === 'start') {
      startWindow(plan.startCs);
    } else if (plan.kind === 'none') {
      stopCurrent();
      void maybeEndOfStream();
    }
  }

  // The element ends with the media only once the stream is declared ended;
  // that is only done when nothing is missing from the position to the end
  // (the end a window reached, else the length of the media).
  function maybeEndOfStream() {
    return exclusive(() => {
      if (!sourceBuffer || mediaSource.readyState !== 'open') {
        return;
      }
      const at = position();
      const lastSec = endSec() - MEDIA_END_TOLERANCE_SEC;
      const range = bufferedRangeAt(sourceBuffer.buffered, at);
      if ((range !== null && range.endSec >= lastSec) || at >= lastSec) {
        mediaSource.endOfStream();
      }
    });
  }

  function refused(window, reason) {
    if (!isCurrent(window)) {
      return;
    }
    window.controller = null;
    const attempt = window.attempt + 1;
    const delay = nextWindowRetry(attempt);
    if (delay !== null) {
      log(`progressive window ${window.startCs} refused (${reason}): retry ${attempt}`);
      window.attempt = attempt;
      window.retryTimer = env.setTimeout(() => {
        window.retryTimer = null;
        startWindow(window.startCs, attempt);
      }, delay);
      return;
    }
    current = null;
    if (!fallback && window.startCs > 0) {
      log('progressive window unavailable: playing from the start');
      fallback = true;
      replan();
      return;
    }
    log(`progressive stream unavailable (${reason})`);
  }

  function fail(window, message) {
    if (!isCurrent(window)) {
      return;
    }
    stopCurrent();
    log(`progressive stream failed: ${message}`);
  }

  // The window begins past the end of the media (HTTP 416).
  function reachedEnd(window) {
    if (!isCurrent(window)) {
      return;
    }
    current = null;
    knownEndSec = window.startCs / 100;
    void maybeEndOfStream();
  }

  // The media itself is served (its ingestion ended): it cannot be appended,
  // so the element plays it directly, from the current position.
  function handOver() {
    const at = position();
    destroy();
    onDirect(windowUrl(url, 0), at);
  }

  // Readies the buffer for the first bytes of `window`: `null` while the
  // response must be read further to know its type, else whether to append.
  async function prepare(window, contentType, head) {
    await opened;
    const type = sourceBufferType(contentType, head);
    if (type === null) {
      return null;
    }
    if (!isCurrent(window)) {
      return false;
    }
    if (typeof type !== 'string') {
      if (type.plain) {
        handOver();
      } else {
        fail(window, 'unsupported codecs');
      }
      return false;
    }
    if (!sourceBuffer) {
      if (!env.MediaSource.isTypeSupported(type)) {
        fail(window, `unsupported type ${type}`);
        return false;
      }
      sourceBuffer = mediaSource.addSourceBuffer(type);
      if (Number.isFinite(durationSec)) {
        mediaSource.duration = durationSec;
      }
    }
    const offsetSec = window.startCs / 100;
    await exclusive(() => {
      // Setting the offset reopens a stream declared ended (`abort` refuses
      // one); `abort` drops what the previous window left half parsed, and
      // must come before the offset otherwise.
      if (mediaSource.readyState === 'ended') {
        sourceBuffer.timestampOffset = offsetSec;
      }
      sourceBuffer.abort();
      sourceBuffer.timestampOffset = offsetSec;
    });
    return isCurrent(window);
  }

  // Resolves once `operation` (an append or a removal) finished; rejects when
  // the browser could not parse what was appended.
  function update(operation) {
    return new Promise((resolve, reject) => {
      const cleanup = () => {
        sourceBuffer.removeEventListener('updateend', done);
        sourceBuffer.removeEventListener('error', failed);
      };
      const done = () => {
        cleanup();
        resolve(true);
      };
      const failed = () => {
        cleanup();
        reject(new Error('append failed'));
      };
      sourceBuffer.addEventListener('updateend', done);
      sourceBuffer.addEventListener('error', failed);
      try {
        operation();
      } catch (error) {
        cleanup();
        reject(error);
      }
    });
  }

  // The browser refused an append for lack of room: drop the range farthest
  // from the playback position, else what lies well behind it.
  function makeRoom() {
    const at = position();
    const ranges = rangesOf(sourceBuffer.buffered);
    const distance = (range) => (range.endSec < at ? at - range.endSec : Math.max(0, range.startSec - at));
    const farthest = ranges.filter((range) => distance(range) > 0).sort((a, b) => distance(b) - distance(a))[0];
    if (farthest) {
      return update(() => sourceBuffer.remove(farthest.startSec, farthest.endSec));
    }
    // Only the range being played is left.
    const [playing] = ranges;
    if (playing && at - KEEP_BEHIND_SEC > playing.startSec) {
      return update(() => sourceBuffer.remove(playing.startSec, at - KEEP_BEHIND_SEC));
    }
    return false;
  }

  function waitForRoom() {
    return new Promise((resolve) => {
      quotaTimer = env.setTimeout(() => {
        quotaTimer = null;
        resolve();
      }, QUOTA_RETRY_MS);
    });
  }

  // Appends `bytes` of `window`, making room as long as the browser refuses
  // them for lack of it. False when the window stopped meanwhile.
  async function appendChunk(window, bytes) {
    for (;;) {
      try {
        await exclusive(() => update(() => sourceBuffer.appendBuffer(bytes)));
        break;
      } catch (error) {
        if (error.name !== 'QuotaExceededError') {
          throw error;
        }
      }
      if (!(await exclusive(makeRoom))) {
        await waitForRoom();
      }
      // Another window may have moved the offset: these bytes are not its.
      if (!isCurrent(window)) {
        break;
      }
    }
    return isCurrent(window);
  }

  // Where `window` appends next, after an append: the end of the range it
  // fills. A window that reached data received earlier would only fetch it
  // again: it then stands where that data begins, and the next plan replaces
  // it with a window after that data.
  function advanceFrontier(window, before) {
    const nextStart = before.map((range) => range.startSec).find((startSec) => startSec > window.frontierSec);
    const range = bufferedRangeAt(sourceBuffer.buffered, window.frontierSec);
    if (range !== null) {
      window.frontierSec = range.endSec > nextStart ? nextStart : range.endSec;
    }
  }

  async function runWindow(window) {
    let response;
    try {
      response = await env.fetch(windowUrl(url, window.startCs), { signal: window.controller.signal });
    } catch {
      refused(window, 'network');
      return;
    }
    if (!response.ok) {
      void response.body.cancel().catch(() => {});
      if (response.status === 416) {
        reachedEnd(window);
      } else if (response.status === 503) {
        refused(window, 'HTTP 503');
      } else {
        // Only a refused window comes back; any other answer will not change.
        fail(window, `HTTP ${response.status}`);
      }
      return;
    }
    const contentType = response.headers.get('content-type');
    const reader = response.body.getReader();
    let head = null;
    let appended = false;
    for (;;) {
      // `null`: the stream was cut.
      const result = await reader.read().catch(() => null);
      // The window stopped while the bytes were on their way.
      if (!isCurrent(window)) {
        void reader.cancel().catch(() => {});
        return;
      }
      if (result === null && !appended) {
        refused(window, 'read');
        return;
      }
      // A stream cut after some media ends early: what it brought is kept and
      // the next window starts where it stopped.
      if (result === null || result.done) {
        break;
      }
      let chunk = result.value;
      if (head !== false) {
        head = head ? concatBytes(head, chunk) : chunk;
        const ready = await prepare(window, contentType, head);
        if (ready === null) {
          continue;
        }
        if (!ready) {
          void reader.cancel().catch(() => {});
          return;
        }
        chunk = head;
        head = false;
      }
      const before = rangesOf(sourceBuffer.buffered);
      const frontierBefore = window.frontierSec;
      try {
        if (!(await appendChunk(window, chunk))) {
          return;
        }
      } catch (error) {
        fail(window, error.message);
        return;
      }
      advanceFrontier(window, before);
      // Only media counts: a header alone does not move the frontier.
      if (window.frontierSec > frontierBefore) {
        appended = true;
        window.attempt = 0;
      }
      replan();
    }
    finished(window, appended);
  }

  function finished(window, appended) {
    if (!appended) {
      refused(window, 'empty');
      return;
    }
    current = null;
    if (!Number.isFinite(durationSec) || window.frontierSec >= durationSec - EARLY_END_TOLERANCE_SEC) {
      knownEndSec = window.frontierSec;
    }
    // A window that ended early is followed by one where it stopped.
    replan();
    void maybeEndOfStream();
  }

  function onLoadedMetadata() {
    const target = pendingPositionSec;
    pendingPositionSec = null;
    if (element.currentTime !== target) {
      element.currentTime = target;
    }
  }

  function destroy() {
    if (destroyed) {
      return;
    }
    destroyed = true;
    stopCurrent();
    env.clearTimeout(quotaTimer);
    element.removeEventListener('loadedmetadata', onLoadedMetadata);
    element.removeEventListener('waiting', replan);
    env.URL.revokeObjectURL(objectUrl);
  }

  function seek(positionSec) {
    if (destroyed) {
      return;
    }
    if (element.readyState < HAVE_METADATA) {
      pendingPositionSec = positionSec;
    }
    element.currentTime = positionSec;
    replan();
  }

  mediaSource.addEventListener('sourceopen', resolveOpened);
  // Released element (stop, next media): the stream stops with it.
  mediaSource.addEventListener('sourceclose', destroy);
  element.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
  element.addEventListener('waiting', replan);
  element.src = objectUrl;
  startWindow(Math.round(baseSec * 100));

  return {
    objectUrl,
    seek,
    destroy,
    /** Whether only the stream from its start can still be fetched. */
    get fallback() {
      return fallback;
    },
  };
}
