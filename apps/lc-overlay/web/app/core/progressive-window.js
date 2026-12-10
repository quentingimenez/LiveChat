/**
 * Progressive media windows.
 *
 * A media still being downloaded and normalized is served by a growing stream
 * that begins at `startCs` (centiseconds). It has no byte ranges: a position
 * the overlay has not received is reached by asking for a new window that
 * begins there.
 *
 * The overlay keeps what it received (see `progressive-player.js`): every
 * window is appended to the same Media Source buffer on one absolute timeline,
 * so a position received once is played again without a new request, until
 * the browser drops it to make room. These helpers decide which window, if
 * any, the player needs next.
 *
 * Pure ES module: no DOM global is touched at import time, so the Node unit
 * tests can load it directly.
 */

// The stream keeps growing while the player reads it: a position this close
// past the last received data is considered reached by the window feeding it.
const WINDOW_END_TOLERANCE_SEC = 0.25;

// Data reaching this close to the end of the media reaches the end.
export const MEDIA_END_TOLERANCE_SEC = 0.125;

// What follows the received data around the position is fetched once the
// playback comes this close to its end: a seek back into a long received part
// does not start a window (an encoder on the server) it may never need.
export const CONTINUE_AHEAD_SEC = 15;

/**
 * Return `url` with its `startCs` query parameter set to the integer
 * `startCs`. A value at or below zero removes the parameter.
 *
 * Every other parameter is kept and the fragment is dropped (`#t=` would make
 * the player seek a second time inside the window). An invalid URL is returned
 * unchanged.
 *
 * @param {string} url
 * @param {number} startCs
 * @returns {string}
 */
export function windowUrl(url, startCs) {
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    return url;
  }
  const value = Number(startCs);
  const centiseconds = Number.isFinite(value) ? Math.round(value) : 0;
  if (centiseconds > 0) {
    parsed.searchParams.set('startCs', `${centiseconds}`);
  } else {
    parsed.searchParams.delete('startCs');
  }
  parsed.hash = '';
  return parsed.toString();
}

/**
 * The received range holding `sec` (absolute media position), or `null`.
 * A position just past the end of a range counts: the window feeding it is
 * about to append it.
 *
 * `gaps` are parts where none of the tracks has media, found at the start of
 * a window (see `progressive-player.js`): the player moves a position there
 * to the media that follows, so it belongs to the range beginning where the
 * gap ends.
 *
 * @param {TimeRanges | null} buffered `null` before any data
 * @param {number} sec
 * @param {{ startSec: number, endSec: number }[]} [gaps]
 * @returns {{ startSec: number, endSec: number } | null}
 */
export function bufferedRangeAt(buffered, sec, gaps = []) {
  for (let index = 0; index < (buffered?.length ?? 0); index += 1) {
    const startSec = buffered.start(index);
    const endSec = buffered.end(index);
    if (sec >= startSec && sec <= endSec + WINDOW_END_TOLERANCE_SEC) {
      return { startSec, endSec };
    }
  }
  const gap = gaps.find((entry) => sec >= entry.startSec && sec < entry.endSec);
  const after = gap ? bufferedRangeAt(buffered, gap.endSec) : null;
  return after === null ? null : { startSec: gap.startSec, endSec: after.endSec };
}

/**
 * What the player must fetch so that the playback position can play on.
 *
 * - `keep`: the window being fetched (or waiting for its retry) feeds the
 *   position, nothing changes;
 * - `start`: fetch the window that begins at `startCs`, replacing the current
 *   one. It begins where the received data around the position stops, or at
 *   the position itself when it was never received (or was dropped). After
 *   every window was refused (`fallback`), only the stream from its start can
 *   be fetched;
 * - `wait`: the received data around the position lasts more than
 *   `CONTINUE_AHEAD_SEC`; what follows it is fetched later, a window still
 *   being fetched elsewhere is stopped;
 * - `none`: everything from the position to the end of the media is received;
 *   a window still being fetched elsewhere is stopped.
 *
 * @param {{
 *   buffered: TimeRanges | null,
 *   gaps?: { startSec: number, endSec: number }[],
 *   positionSec: number,
 *   endSec: number,
 *   active: { frontierSec: number } | null,
 *   fallback: boolean,
 * }} input `positionSec` is at least 0; `endSec` is the end of the media
 *   (`Infinity` when unknown); `gaps` as for `bufferedRangeAt`;
 *   `active.frontierSec` is where the current window appends next.
 * @returns {{ kind: 'keep' } | { kind: 'wait' } | { kind: 'none' } | { kind: 'start', startCs: number }}
 */
export function planFetch({ buffered, gaps = [], positionSec, endSec, active, fallback }) {
  const range = bufferedRangeAt(buffered, positionSec, gaps);
  const needSec = range === null ? positionSec : range.endSec >= endSec - MEDIA_END_TOLERANCE_SEC ? null : range.endSec;
  if (active) {
    const frontier = active.frontierSec;
    // The stream from its start reaches any later position, slowly.
    const feeds =
      needSec !== null &&
      (fallback ? frontier <= needSec + WINDOW_END_TOLERANCE_SEC : Math.abs(frontier - needSec) <= WINDOW_END_TOLERANCE_SEC);
    if (feeds) {
      return { kind: 'keep' };
    }
  }
  if (needSec === null) {
    return { kind: 'none' };
  }
  if (needSec - positionSec > CONTINUE_AHEAD_SEC) {
    return { kind: 'wait' };
  }
  // Rounded down: the window overlaps what was received instead of leaving
  // a gap the player would stop at.
  const startCs = fallback ? 0 : Math.floor(needSec * 100);
  return { kind: 'start', startCs };
}

/**
 * Position the media at `media.url` begins at, in seconds, or `null` when the
 * payload is not a progressive one. Zero is valid (the stream begins at the
 * start of the media).
 *
 * @param {{ progressiveStartCs?: number } | null | undefined} mediaPayload
 * @returns {number | null}
 */
export function progressiveBaseSec(mediaPayload) {
  const startCs = mediaPayload?.progressiveStartCs;
  return Number.isFinite(startCs) && startCs >= 0 ? startCs / 100 : null;
}

/**
 * Delay before retrying a refused window, in milliseconds, or `null` to give up
 * after the fifth retry.
 *
 * @param {number} attempt 1-based retry number
 * @returns {number | null}
 */
export function nextWindowRetry(attempt) {
  return Number.isInteger(attempt) && attempt >= 1 && attempt <= 5 ? 1000 : null;
}
