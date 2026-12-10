// Ballistics of the soundboard level meter of the settings: the shell gives
// raw dBFS levels ~20 times a second, the bars follow them the way a studio
// meter does so they stay readable. The bar jumps up at once and falls back
// at 20 dB per second; a peak mark stays at the loudest level for a second,
// then lets go. Pure: the page feeds it the levels and the time elapsed.

export const METER_FLOOR_DB = -60;
export const FALL_DB_PER_S = 20;
export const PEAK_HOLD_MS = 1000;

export function idleMeter() {
  return { level: METER_FLOOR_DB, peak: METER_FLOOR_DB, peakAgeMs: 0 };
}

// The next state of a bar after `dtMs`, for the level `inputDb` just read
// (`null`: silence).
export function step(state, inputDb, dtMs) {
  const previous = state || idleMeter();
  const input = Number.isFinite(inputDb) ? Math.max(METER_FLOOR_DB, inputDb) : METER_FLOOR_DB;
  const fallen = previous.level - (FALL_DB_PER_S * dtMs) / 1000;
  const level = Math.max(input, fallen, METER_FLOOR_DB);
  if (level >= previous.peak) {
    return { level, peak: level, peakAgeMs: 0 };
  }
  const peakAgeMs = previous.peakAgeMs + dtMs;
  if (peakAgeMs >= PEAK_HOLD_MS) {
    return { level, peak: level, peakAgeMs: 0 };
  }
  return { level, peak: previous.peak, peakAgeMs };
}

// The readout next to a bar: whole dB with the real minus sign, a dash when
// the bar is at the floor (silence).
export function meterReadout(db) {
  if (!Number.isFinite(db) || db <= METER_FLOOR_DB) {
    return '—';
  }
  const whole = Math.round(db);
  if (whole > 0) {
    return `+${whole} dB`;
  }
  return whole < 0 ? `−${-whole} dB` : '0 dB';
}

// Width of a bar, in percent: the floor is empty, 0 dBFS full.
export function meterPercent(db) {
  if (!Number.isFinite(db)) {
    return 0;
  }
  const percent = ((db - METER_FLOOR_DB) / -METER_FLOOR_DB) * 100;
  return Math.min(100, Math.max(0, percent));
}
