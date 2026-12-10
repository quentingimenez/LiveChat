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
 * - what follows the received data is fetched once the playback nears it;
 * - when the browser needs room, it drops what lies farthest from the playback
 *   position; a position dropped that way is fetched again when played.
 *
 * Each window keeps the tracks that start late where they start
 * (`mp4-timeline.js`): Chromium would play them early.
 *
 * A window can be refused for a while (an encoder busy, an answer that may
 * not last): it is retried, then the stream is fetched from its start, which
 * reaches every position, slowly: after a minute without reaching it, the play
 * goes on from the start. A stream that cannot be played, or an address the
 * server refuses (403), makes the element fail, as a source it cannot load
 * would.
 *
 * A complete file (the ingestion ended meanwhile) cannot be appended: what is
 * in memory still plays from there, and the element is handed over to the
 * file (`onDirect`) once the position leaves it.
 *
 * The DOM and network objects are injected (`env`), so the Node unit tests
 * drive the real player with fakes.
 */

import { sourceBufferType } from './mp4-init.js';
import { alignLateTracks } from './mp4-timeline.js';
import {
  MEDIA_END_TOLERANCE_SEC,
  bufferedRangeAt,
  nextWindowRetry,
  planFetch,
  windowUrl,
} from './progressive-window.js';

const HAVE_METADATA = 1;
const HAVE_FUTURE_DATA = 3;
// The play duration is rounded up to the second: a window that stops closer
// than this to it reached the end of the media; farther, its output failed.
const EARLY_END_TOLERANCE_SEC = 1.5;
// When the browser could not make room by itself, the player waits this long
// for the playback to use what lies ahead before appending again.
const QUOTA_RETRY_MS = 1000;
// Seconds kept behind the playback position when nothing else can be dropped.
const KEEP_BEHIND_SEC = 5;
// How long the stream from the start may take to reach the position before
// the play goes on from the start.
export const FALLBACK_TARGET_TIMEOUT_MS = 60000;
// A playback this close to the end of the data in memory has reached it.
const MEMORY_END_SEC = 0.25;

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
  // Started when the stream from the start has to reach the position.
  let fallbackTimer = null;
  // The server serves the complete file: nothing more is appended.
  let complete = false;
  // End of the media, once a window reached it.
  let knownEndSec = null;
  const endSec = () => knownEndSec ?? durationSec;
  // Parts where no track has media, at the start of a window: they count as
  // received, and the element is moved past them (see `pastGap`).
  const gaps = [];
  // Position asked before the element knew its metadata.
  let pendingPositionSec = baseSec;
  // The window being fetched or waiting for its retry:
  // { startCs, frontierSec, controller, retryTimer, attempt, appended,
  //   appending, align }.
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

  function rangeAtPosition() {
    return bufferedRangeAt(sourceBuffer?.buffered ?? null, position(), gaps);
  }

  // Where the media begins when `sec` is in a gap, else `sec`. Chromium plays
  // a part without media only near the start of the media or when it is
  // short (a frame): elsewhere the element waits there for ever. A gap that
  // media received since then fills is played.
  function pastGap(sec) {
    if (bufferedRangeAt(sourceBuffer?.buffered ?? null, sec) !== null) {
      return sec;
    }
    return gaps.find((entry) => sec >= entry.startSec && sec < entry.endSec)?.endSec ?? sec;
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
      // Some of its media was appended.
      appended: false,
      // Moves its late tracks (`null`: appended as it comes).
      align: null,
    };
    current = window;
    runWindow(window).catch((error) => fail(window, error.message));
  }

  function replan() {
    // The browser shows the bytes of an append in its ranges before it says
    // the append ended: the frontier is behind them until then, and the
    // window plans again once it moved it.
    if (current?.appending) {
      return;
    }
    // An element waiting in a gap (a seek is moved past it at once).
    if (element.readyState < HAVE_FUTURE_DATA) {
      const at = element.currentTime;
      const target = pastGap(at);
      if (target !== at) {
        element.currentTime = target;
      }
    }
    if (complete) {
      playFromMemory();
      return;
    }
    const plan = planFetch({
      buffered: sourceBuffer?.buffered ?? null,
      gaps,
      positionSec: position(),
      endSec: endSec(),
      active: current,
      fallback,
    });
    if (plan.kind === 'start') {
      startWindow(plan.startCs);
    } else if (plan.kind !== 'keep') {
      stopCurrent();
    }
    if (plan.kind === 'none') {
      void maybeEndOfStream();
    }
    if (fallback) {
      watchFallback();
    }
  }

  // The stream from its start has a minute to reach the position; then the
  // play goes on from the start, as it did before the player kept windows.
  function watchFallback() {
    if (rangeAtPosition() !== null) {
      env.clearTimeout(fallbackTimer);
      fallbackTimer = null;
      return;
    }
    if (fallbackTimer !== null) {
      return;
    }
    fallbackTimer = env.setTimeout(() => {
      fallbackTimer = null;
      log('progressive position not reached in time: playing from the start');
      element.currentTime = 0;
      replan();
    }, FALLBACK_TARGET_TIMEOUT_MS);
  }

  // The media is complete: what is in memory plays from there; the file
  // takes over once the position leaves it, or reaches its end.
  function playFromMemory() {
    const range = rangeAtPosition();
    if (range !== null && range.endSec >= endSec() - MEDIA_END_TOLERANCE_SEC) {
      void maybeEndOfStream();
    } else if (range === null || position() >= range.endSec - MEMORY_END_SEC) {
      handOver();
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
      const range = bufferedRangeAt(sourceBuffer.buffered, at, gaps);
      if ((range !== null && range.endSec >= lastSec) || at >= lastSec) {
        mediaSource.endOfStream();
      }
    });
  }

  // The element fails as with a source it cannot load: it reports the error
  // (diagnostics) and its spinner goes. A source not open yet fails once open.
  async function failStream(error) {
    await opened;
    await exclusive(() => {
      if (!destroyed && mediaSource.readyState === 'open') {
        mediaSource.endOfStream(error);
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
    void failStream('network');
  }

  function fail(window, message, error = 'network') {
    if (!isCurrent(window)) {
      return;
    }
    stopCurrent();
    log(`progressive stream failed: ${message}`);
    void failStream(error);
  }

  // The window begins past the end of the media (HTTP 416).
  function reachedEnd(window) {
    if (!isCurrent(window)) {
      return;
    }
    current = null;
    knownEndSec = window.startCs / 100;
    if (!sourceBuffer) {
      // Nothing was received before that end: there is nothing to play.
      log('progressive stream starts past its end');
      void failStream('network');
      return;
    }
    void maybeEndOfStream();
  }

  // The element plays the file itself, from the current position.
  function handOver() {
    const at = position();
    destroy();
    onDirect(windowUrl(url, 0), at);
  }

  // Readies the buffer for the first bytes of `window`: `null` while the
  // response must be read further to know its type, `false` when nothing is
  // to be appended, else the bytes to append first.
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
        current = null;
        complete = true;
        replan();
      } else {
        fail(window, 'unsupported codecs', 'decode');
      }
      return false;
    }
    if (!sourceBuffer) {
      if (!env.MediaSource.isTypeSupported(type)) {
        fail(window, `unsupported type ${type}`, 'decode');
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
    if (!isCurrent(window)) {
      return false;
    }
    // `null` for a MP3, which has no MP4 header.
    const aligned = alignLateTracks(head);
    window.align = aligned?.push ?? null;
    return aligned?.head ?? head;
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
      // Until its frontier moved (`runWindow`).
      window.appending = true;
      try {
        await exclusive(() => update(() => sourceBuffer.appendBuffer(bytes)));
        break;
      } catch (error) {
        window.appending = false;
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

  // Where `window` appends next, after an append: the end of the last range
  // its media made or extended (`before`: the ranges before the append). A
  // window that reached data received earlier would only fetch it again: it
  // then stands where that data begins, and the next plan replaces it with a
  // window after that data. A part missing inside the window leaves the
  // range before it as it was: the next plan fetches it again.
  //
  // The first media of a window may begin after its start, where no track
  // has media yet (a track that starts late, in a browser that does not move
  // the start of its range back): that part is a gap, which the element is
  // moved past.
  function advanceFrontier(window, before) {
    const made = rangesOf(sourceBuffer.buffered).filter(
      (range) => !before.some((old) => old.startSec <= range.startSec && range.endSec <= old.endSec),
    );
    if (made.length === 0) {
      return;
    }
    if (!window.appended && made[0].startSec > window.frontierSec) {
      gaps.push({ startSec: window.frontierSec, endSec: made[0].startSec });
    }
    const { endSec } = made[made.length - 1];
    const nextStart = before.map((old) => old.startSec).find((startSec) => startSec > window.frontierSec);
    window.frontierSec = endSec > nextStart ? nextStart : endSec;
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
      } else if (response.status === 403) {
        // A signed address refused (expired or invalid) is never accepted
        // again: a new one only comes with a new play.
        fail(window, 'HTTP 403, address refused');
      } else {
        // Before the player, the element retried every window that failed:
        // an encoder busy (503), a media that may come back.
        refused(window, `HTTP ${response.status}`);
      }
      return;
    }
    const contentType = response.headers.get('content-type');
    const reader = response.body.getReader();
    let head = null;
    for (;;) {
      // `null`: the stream was cut.
      const result = await reader.read().catch(() => null);
      // The window stopped while the bytes were on their way.
      if (!isCurrent(window)) {
        void reader.cancel().catch(() => {});
        return;
      }
      if (result === null) {
        if (!window.appended) {
          refused(window, 'read');
          return;
        }
        // A cut is not the end of the media: what the stream brought is kept
        // and the next window starts where it stopped.
        current = null;
        replan();
        return;
      }
      if (result.done) {
        break;
      }
      let chunk = result.value;
      if (head !== false) {
        head = head ? concatBytes(head, chunk) : chunk;
        const ready = await prepare(window, contentType, head);
        if (ready === null) {
          continue;
        }
        if (ready === false) {
          void reader.cancel().catch(() => {});
          return;
        }
        chunk = ready;
        head = false;
      } else if (window.align) {
        chunk = window.align(chunk);
      }
      // A fragment held until its end arrives.
      if (chunk.length === 0) {
        continue;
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
      window.appending = false;
      // Only media counts: a header alone does not move the frontier.
      if (window.frontierSec > frontierBefore) {
        window.appended = true;
        window.attempt = 0;
      }
      replan();
    }
    finished(window);
  }

  function finished(window) {
    if (!window.appended) {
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
    env.clearTimeout(fallbackTimer);
    element.removeEventListener('loadedmetadata', onLoadedMetadata);
    element.removeEventListener('waiting', replan);
    element.removeEventListener('timeupdate', replan);
    env.URL.revokeObjectURL(objectUrl);
  }

  function seek(positionSec) {
    if (destroyed) {
      return;
    }
    const target = pastGap(positionSec);
    if (element.readyState < HAVE_METADATA) {
      pendingPositionSec = target;
    }
    element.currentTime = target;
    // A new position gives the stream from the start its whole delay.
    env.clearTimeout(fallbackTimer);
    fallbackTimer = null;
    replan();
  }

  mediaSource.addEventListener('sourceopen', resolveOpened);
  // Released element (stop, next media): the stream stops with it.
  mediaSource.addEventListener('sourceclose', destroy);
  element.addEventListener('loadedmetadata', onLoadedMetadata, { once: true });
  // A stall, and the playback nearing the end of what was received.
  element.addEventListener('waiting', replan);
  element.addEventListener('timeupdate', replan);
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
