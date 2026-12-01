// Pure tests of the board start-offset helpers.
//
// They pin the contract of the field: empty means "no offset", 0 is valid,
// seconds are accepted at the centisecond (two decimals), and an offset can
// never reach the end of a known media.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  formatStartOffset,
  INVALID_START_OFFSET_MESSAGE,
  parseStartOffset,
  playerStartOffset,
  START_OFFSET_TOO_LONG_MESSAGE,
} from '../../web/app/core/start-offset.js';
import { createOverlayLegacyUtils } from '../../web/dist/renderer/overlay/legacy-utils.js';

test('parseStartOffset treats an empty field as no offset', () => {
  for (const raw of [null, undefined, '', '   ']) {
    assert.deepEqual(parseStartOffset(raw, 120), { ok: true, value: null });
  }
});

test('parseStartOffset accepts zero and whole seconds before the end', () => {
  assert.deepEqual(parseStartOffset('0', 120), { ok: true, value: 0 });
  assert.deepEqual(parseStartOffset(' 42 ', 120), { ok: true, value: 42 });
  assert.deepEqual(parseStartOffset(42, 120), { ok: true, value: 42 });
  assert.deepEqual(parseStartOffset('119', 120), { ok: true, value: 119 });
});

test('parseStartOffset accepts one or two decimals with a dot or a comma', () => {
  assert.deepEqual(parseStartOffset('12.34', 120), { ok: true, value: 12.34 });
  assert.deepEqual(parseStartOffset('12,34', 120), { ok: true, value: 12.34 });
  assert.deepEqual(parseStartOffset('0.01', 120), { ok: true, value: 0.01 });
  assert.deepEqual(parseStartOffset('0,5', 120), { ok: true, value: 0.5 });
  assert.deepEqual(parseStartOffset('119.99', 120), { ok: true, value: 119.99 });
});

test('parseStartOffset accepts any whole second when the duration is unknown', () => {
  for (const duration of [null, undefined, 0]) {
    assert.deepEqual(parseStartOffset('7200', duration), { ok: true, value: 7200 });
    assert.deepEqual(parseStartOffset('7.25', duration), { ok: true, value: 7.25 });
  }
});

test('parseStartOffset rejects signs, more than two decimals and non-numbers', () => {
  for (const raw of ['-1', '+5', '1.234', '1,234', 'abc', '1e3', '1.', '.5']) {
    assert.deepEqual(
      parseStartOffset(raw, 120),
      { ok: false, reason: 'format' },
      `parseStartOffset(${JSON.stringify(raw)})`,
    );
  }
});

test('parseStartOffset rejects an offset at or after the end of the media', () => {
  assert.deepEqual(parseStartOffset('120', 120), { ok: false, reason: 'duration' });
  assert.deepEqual(parseStartOffset('120.00', 120), { ok: false, reason: 'duration' });
  assert.deepEqual(parseStartOffset('121', 120), { ok: false, reason: 'duration' });
});

test('formatStartOffset displays zero as 0:00 instead of hiding it', () => {
  assert.equal(formatStartOffset(0), '0:00');
  assert.equal(formatStartOffset(null), '0:00');
  assert.equal(formatStartOffset(5), '0:05');
  assert.equal(formatStartOffset(75), '1:15');
  // Past an hour the minutes are no longer counted up to 60: the hours come
  // first, without a leading zero.
  assert.equal(formatStartOffset(3599.5), '59:59.5');
  assert.equal(formatStartOffset(3600), '1:00:00');
  assert.equal(formatStartOffset(5405.25), '1:30:05.25');
});

test('formatStartOffset keeps the centiseconds without trailing zeros', () => {
  assert.equal(formatStartOffset(5.5), '0:05.5');
  assert.equal(formatStartOffset(5.25), '0:05.25');
  assert.equal(formatStartOffset(65.05), '1:05.05');
  assert.equal(formatStartOffset(5.555), '0:05.56');
});

test('playerStartOffset rounds the player position to the centisecond', () => {
  assert.equal(playerStartOffset(0), 0);
  assert.equal(playerStartOffset(-2), 0);
  assert.equal(playerStartOffset(12.9), 12.9);
  assert.equal(playerStartOffset(1.234), 1.23);
  assert.equal(playerStartOffset(1.235), 1.24);
  assert.equal(playerStartOffset(null), 0);
  assert.equal(playerStartOffset(Number.NaN), 0);
});

test('the user-facing messages mention the centisecond and the duration', () => {
  assert.match(INVALID_START_OFFSET_MESSAGE, /centième/);
  assert.match(START_OFFSET_TOO_LONG_MESSAGE, /inférieur/);
});

test('the overlay resolves the precise payload offset first', () => {
  const utils = createOverlayLegacyUtils();
  assert.equal(utils.resolveStartOffsetSec({ startOffsetCs: 1234 }), 12.34);
  assert.equal(utils.resolveStartOffsetSec({ startOffsetCs: 0, startOffsetSec: 7 }), 7);
  assert.equal(utils.resolveStartOffsetSec({ startOffsetSec: 7 }), 7);
  assert.equal(
    utils.resolveStartOffsetSec({ url: 'http://127.0.0.1:3000/overlay/media/a?startOffsetSec=5.5#t=5.5' }),
    5.5,
  );
  assert.equal(utils.resolveStartOffsetSec({ startOffsetCs: 0 }), null);
});

test('a decimal offset survives the media URL round-trip', () => {
  const utils = createOverlayLegacyUtils();
  assert.equal(utils.parseStartOffsetFromMediaUrl('http://x/media/a?startOffsetSec=1.23#t=1.23'), 1.23);
  assert.equal(utils.parseStartOffsetFromMediaUrl('http://x/media/a#t=1.23'), 1.23);
  assert.equal(utils.getStartOffsetSec(1.234), 1.23);
  assert.equal(utils.getStartOffsetSec(0.004), null);
});
