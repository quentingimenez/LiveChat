// Start offset chosen for an audio/video board item.
//
// The offset is stored on the board item and applied when the item is sent to
// overlays; the media itself is never trimmed. This module holds the pure
// parsing/formatting rules shared by the board detail field and its tests.
//
// Values are expressed in seconds with a centisecond precision (two decimals),
// the unit stored by the server as integer centiseconds.

import { formatDuration } from './format.js';

export const INVALID_START_OFFSET_MESSAGE =
  'L’offset doit être un nombre de secondes positif, au centième près (deux décimales maximum).';

export const START_OFFSET_TOO_LONG_MESSAGE =
  'L’offset doit être strictement inférieur à la durée du média.';

const CENTISECONDS = 100;

function roundCentiseconds(value) {
  return Math.round(value * CENTISECONDS) / CENTISECONDS;
}

/**
 * Parses the raw value of the offset field.
 *
 * An empty field means "no offset" (`null`). Otherwise the value must be a
 * positive number of seconds with at most two decimals, and — when the
 * duration is known — strictly before the end of the media.
 *
 * @param {unknown} raw
 * @param {number|null|undefined} durationSec
 * @returns {{ok: true, value: number|null} | {ok: false, reason: 'format'|'duration'}}
 */
export function parseStartOffset(raw, durationSec) {
  const text = String(raw ?? '').trim();
  if (!text) {
    return { ok: true, value: null };
  }
  if (!/^\d+(?:[.,]\d{1,2})?$/.test(text)) {
    return { ok: false, reason: 'format' };
  }
  const value = roundCentiseconds(Number(text.replace(',', '.')));
  if (!Number.isFinite(value)) {
    return { ok: false, reason: 'format' };
  }
  if (
    Number.isFinite(durationSec) &&
    durationSec > 0 &&
    Math.round(value * CENTISECONDS) >= Math.round(durationSec * CENTISECONDS)
  ) {
    return { ok: false, reason: 'duration' };
  }
  return { ok: true, value };
}

/**
 * Formats a stored offset for display at the centisecond: `0:05`, `0:05.5`,
 * `0:05.25` or, past an hour, `1:30:05.25`. The hours stay unpadded, like the
 * minutes, while minutes and seconds keep two digits. `0` is a real value
 * (explicit start), unlike `formatDuration`'s "unknown" result.
 *
 * @param {number|null|undefined} seconds
 * @returns {string}
 */
export function formatStartOffset(seconds) {
  const value = Number(seconds);
  if (!Number.isFinite(value) || value <= 0) {
    return '0:00';
  }
  const total = Math.round(value * CENTISECONDS);
  const hours = Math.floor(total / (3600 * CENTISECONDS));
  const minutes = Math.floor((total % (3600 * CENTISECONDS)) / (60 * CENTISECONDS));
  const whole = Math.floor((total % (60 * CENTISECONDS)) / CENTISECONDS);
  const fraction = total % CENTISECONDS;
  const base =
    hours > 0
      ? `${hours}:${String(minutes).padStart(2, '0')}:${String(whole).padStart(2, '0')}`
      : `${minutes}:${String(whole).padStart(2, '0')}`;
  if (fraction === 0) {
    return base;
  }
  return `${base}.${String(fraction).padStart(2, '0').replace(/0$/, '')}`;
}

/**
 * Player position rounded to the centisecond, for the live position shown
 * next to the saved offset.
 *
 * @param {number|null|undefined} currentTime
 * @returns {number}
 */
export function playerStartOffset(currentTime) {
  const value = Number(currentTime);
  if (!Number.isFinite(value) || value <= 0) {
    return 0;
  }
  return roundCentiseconds(value);
}
