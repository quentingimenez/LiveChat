/**
 * Progressive media windows.
 *
 * A media still being downloaded and normalized is served by a growing stream
 * that begins at `startCs` (centiseconds). It has no byte ranges: the player can
 * only seek inside what it has already buffered, so any other position is
 * reached by loading a new window at that position.
 *
 * Pure ES module: no DOM global is touched at import time, so the Node unit
 * tests can load it directly.
 */

// The stream keeps growing while the player reads it: a target this close past
// the last buffered byte is considered reachable.
const WINDOW_END_TOLERANCE_SEC = 0.25;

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
 * Whether `targetSec` (an absolute media position) lies inside a buffered range
 * of `element`, whose content starts at `baseSec`. A target before the window
 * base, or past every buffered range, needs a new window.
 *
 * @param {{ buffered?: TimeRanges }} element
 * @param {number} targetSec
 * @param {number} baseSec
 * @returns {boolean}
 */
export function isPlayable(element, targetSec, baseSec) {
  const buffered = element && element.buffered;
  if (!buffered || typeof buffered.length !== 'number') {
    return false;
  }
  const relativeSec = Number(targetSec) - Number(baseSec);
  if (!Number.isFinite(relativeSec) || relativeSec < 0) {
    return false;
  }
  try {
    for (let index = 0; index < buffered.length; index += 1) {
      const startSec = Number(buffered.start(index));
      const endSec = Number(buffered.end(index));
      if (relativeSec >= startSec && relativeSec <= endSec + WINDOW_END_TOLERANCE_SEC) {
        return true;
      }
    }
  } catch {
    return false;
  }
  return false;
}

/**
 * Absolute media position of the element: the window base plus its own time.
 *
 * @param {{ currentTime: number }} element
 * @param {number} baseSec
 * @returns {number}
 */
export function mediaPosition(element, baseSec) {
  return Number(baseSec) + Number(element.currentTime);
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
  const startCs = mediaPayload && typeof mediaPayload === 'object' ? mediaPayload.progressiveStartCs : undefined;
  if (typeof startCs !== 'number' || !Number.isFinite(startCs) || startCs < 0) {
    return null;
  }
  return startCs / 100;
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

/**
 * How the overlay applies a shared seek position on a progressive media.
 *
 * @param {{ progressive: { url: string, baseSec: number } | null, element: { buffered?: TimeRanges } | null }} playback
 * @param {number} positionMs absolute media position
 * @returns {{ kind: 'seek', currentTime: number } | { kind: 'window', url: string, baseSec: number }}
 */
export function planSeek({ progressive, element }, positionMs) {
  const targetSec = positionMs / 1000;
  if (!progressive) {
    return { kind: 'seek', currentTime: targetSec };
  }
  const baseSec = Number(progressive.baseSec);
  const windowBaseSec = Number.isFinite(baseSec) ? baseSec : 0;
  if (isPlayable(element, targetSec, windowBaseSec)) {
    return { kind: 'seek', currentTime: targetSec - windowBaseSec };
  }
  const startCs = Math.round(positionMs / 10);
  return {
    kind: 'window',
    url: windowUrl(progressive.url, startCs),
    baseSec: startCs / 100,
  };
}
