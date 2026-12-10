// Ballistics of the soundboard level meter (core/level-meter.js): a bar that
// jumps up at once, falls back at 20 dB per second, never under the −60 dB
// floor, and a peak mark held one second before it lets go. Also the bar's
// width for a level. The shell sends raw dBFS ~20 times a second; without
// these rules the bars would flicker unreadably.

import assert from 'node:assert/strict';
import test from 'node:test';

import { METER_FLOOR_DB, PEAK_HOLD_MS, idleMeter, meterPercent, meterReadout, step } from '../../web/app/core/level-meter.js';

const close = (actual, expected, message) => assert.ok(Math.abs(actual - expected) < 1e-9, `${message}: ${actual} ≠ ${expected}`);

test('the meter starts at the floor', () => {
  assert.equal(METER_FLOOR_DB, -60);
  assert.equal(PEAK_HOLD_MS, 1000);
  assert.deepEqual(idleMeter(), { level: -60, peak: -60, peakAgeMs: 0 });
});

test('a louder input shows at once', () => {
  const next = step(idleMeter(), -12, 50);
  assert.equal(next.level, -12);
  assert.equal(next.peak, -12);
  assert.equal(next.peakAgeMs, 0);
  // From any level, even in the middle of a fall.
  assert.equal(step({ level: -30, peak: -10, peakAgeMs: 400 }, -5, 50).level, -5);
});

test('without input the bar falls 20 dB per second, down to the floor', () => {
  let meter = step(idleMeter(), -10, 50);
  for (let i = 0; i < 20; i += 1) {
    meter = step(meter, null, 50);
  }
  close(meter.level, -30, 'one second later');
  close(step({ level: -10, peak: -10, peakAgeMs: 0 }, null, 250).level, -15, 'a quarter second');
  // A quieter input than the falling bar does not pull it down faster.
  close(step({ level: -10, peak: -10, peakAgeMs: 0 }, -50, 500).level, -20, 'a quieter input');
  // Nor holds it up: the bar stops at the input.
  close(step({ level: -10, peak: -10, peakAgeMs: 0 }, -12, 500).level, -12, 'stops at the input');
  for (const quiet of [null, undefined, -Infinity, -200, Number.NaN]) {
    assert.equal(step({ level: -59, peak: -59, peakAgeMs: 0 }, quiet, 1000).level, METER_FLOOR_DB, String(quiet));
  }
});

test('the peak is held one second, then lets go', () => {
  let meter = step(idleMeter(), -6, 50);
  meter = step(meter, null, 999);
  assert.equal(meter.peak, -6, 'held just under a second');
  assert.equal(meter.peakAgeMs, 999);
  const released = step(meter, null, 1);
  assert.equal(released.peak, released.level, 'let go at one second: back on the bar');
  assert.ok(released.peak < -6);
  assert.equal(released.peakAgeMs, 0);
  // A new high restarts the hold.
  const again = step({ level: -20, peak: -10, peakAgeMs: 900 }, -3, 50);
  assert.equal(again.peak, -3);
  assert.equal(again.peakAgeMs, 0);
  // A steady level on the peak keeps it fresh: the hold restarts.
  const steady = step({ level: -10, peak: -10, peakAgeMs: 900 }, -10, 50);
  assert.equal(steady.peak, -10);
  assert.equal(steady.peakAgeMs, 0);
  // A level under the held peak does not move it.
  const under = step({ level: -20, peak: -10, peakAgeMs: 100 }, -15, 50);
  assert.equal(under.peak, -10);
  assert.equal(under.peakAgeMs, 150);
});

test('a level louder than 0 dBFS is kept as it is', () => {
  assert.equal(step(idleMeter(), 3, 50).level, 3);
});

test('a bar is as wide as its level between the floor and 0 dB', () => {
  assert.equal(meterPercent(METER_FLOOR_DB), 0);
  assert.equal(meterPercent(-30), 50);
  assert.equal(meterPercent(0), 100);
  assert.equal(meterPercent(6), 100, 'clipped at full');
  assert.equal(meterPercent(-90), 0, 'clipped at empty');
  assert.equal(meterPercent(null), 0);
});

test('the readout next to a bar: whole dB, a dash when silent', () => {
  assert.equal(meterReadout(-18.4), '−18 dB');
  assert.equal(meterReadout(-0.3), '0 dB');
  assert.equal(meterReadout(2), '+2 dB');
  assert.equal(meterReadout(METER_FLOOR_DB + 0.4), '−60 dB', 'just over the floor still reads');
  for (const silent of [METER_FLOOR_DB, METER_FLOOR_DB - 10, null, Number.NaN]) {
    assert.equal(meterReadout(silent), '—', String(silent));
  }
});
