// Source range a montage clip keeps, and the lengths the editor reports for it.
//
// The tools edit the clip on stage: its `in` / `out` delimit the source
// seconds that clip keeps, so the trim fields and the cut selection work on
// that range, not on the whole source file. Kept free of DOM so the arithmetic
// can be tested with node:test (see dev/tests/editor-montage-clip.test.mjs).

import { formatClock } from '../../core/editor-helpers.js';
import { clipDuration } from './montage-model.js';

// The model stores its times on the millisecond: showing the same grid keeps
// `6 - 3.4` at `2.6` instead of `2.5999999999999996`.
function roundMs(value) {
  return Math.round(Number(value) * 1000) / 1000;
}

// Source range [in, out] the clip keeps, in source seconds. Null without a
// clip, or when its bounds cannot describe a range.
export function clipRange(clip) {
  if (!clip) {
    return null;
  }
  const start = Math.max(0, Number(clip.in) || 0);
  const end = Number(clip.out);
  if (!Number.isFinite(end) || !(end > start)) {
    return null;
  }
  return { start, end };
}

// Length of the source the clip keeps (out - in): what the media summary calls
// "Durée" while the clip is on stage.
export function clipKeptDuration(clip) {
  const range = clipRange(clip);
  return range ? roundMs(range.end - range.start) : 0;
}

// Length the clip lasts on the timeline: the model's clipDuration, which
// renders the edit, then applies the clip's own montage speed (same order as
// the server), on the millisecond grid.
export function clipResultDuration(clip) {
  return clip ? roundMs(clipDuration(clip)) : 0;
}

// Bounds of the cut tool: the clip's range on stage, or the whole source when
// no clip is shown (the editor's behaviour before the montage).
export function selectionRange(clip, sourceDuration) {
  return clipRange(clip) ?? { start: 0, end: Math.max(0, Number(sourceDuration) || 0) };
}

// Clamps a [from, to] selection to `range`; null when no source is left in it.
// A missing or non-numeric bound becomes NaN, and `end > start` is false for
// NaN: the length and finiteness guards are not needed.
export function clampSelectionToRange(selection, range) {
  if (!range || !Array.isArray(selection)) {
    return null;
  }
  const first = Number(selection[0]);
  const second = Number(selection[1]);
  const start = Math.max(range.start, Math.min(first, second));
  const end = Math.min(range.end, Math.max(first, second));
  return end > start ? [start, end] : null;
}

// Placeholders of the trim fields, in the editor's clock format: the clip's
// range on stage, the whole source when there is none.
export function clipRangePlaceholders(clip, sourceDuration) {
  const range = selectionRange(clip, sourceDuration);
  return { start: formatClock(range.start), end: formatClock(range.end) };
}
