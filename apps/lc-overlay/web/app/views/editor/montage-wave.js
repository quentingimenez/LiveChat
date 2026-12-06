// Waveforms of the montage timeline: the peaks of a decoded source, and the
// bars a clip shows of them once trimmed, cut and sped up.
//
// Pure functions, tested with node:test (dev/tests/montage-mix.test.mjs). The
// timeline paints the bars; the mixed preview decodes the sources and hands
// their peaks over (montage-mix.js).

import { clipDuration, clipSourceTime } from './montage-model.js';

// Peaks kept per second of source: a 10 ms slice still shows a clap at the
// timeline's highest zoom, and a two-minute track stays at 12 000 values.
export const PEAKS_PER_SEC = 100;
// A slice is read at most this many times: a long slice samples every n-th
// value instead of all of them.
const READS_PER_SLICE = 256;

// Loudest sample of each slice of the source, across its channels, scaled so
// the loudest slice is 1: the shape of a quiet track stays readable next to a
// loud one. A silent source stays at zero.
export function peaksFromChannels(channels, sampleRate, perSecond = PEAKS_PER_SEC) {
  const list = Array.from(channels || []).filter((channel) => channel && channel.length > 0);
  const length = list.reduce((longest, channel) => Math.max(longest, channel.length), 0);
  const slice = Math.max(1, Math.round(Number(sampleRate) / perSecond) || 1);
  const stride = Math.max(1, Math.floor(slice / READS_PER_SLICE));
  const peaks = new Float32Array(Math.ceil(length / slice));
  let loudest = 0;
  for (let index = 0; index < peaks.length; index += 1) {
    let peak = 0;
    const from = index * slice;
    for (const channel of list) {
      const end = Math.min(channel.length, from + slice);
      for (let cursor = from; cursor < end; cursor += stride) {
        const value = Math.abs(channel[cursor]);
        if (value > peak) {
          peak = value;
        }
      }
    }
    peaks[index] = peak;
    loudest = Math.max(loudest, peak);
  }
  if (loudest > 0) {
    for (let index = 0; index < peaks.length; index += 1) {
      peaks[index] /= loudest;
    }
  }
  return peaks;
}

// The bars a clip shows of its source's peaks, one every `step` pixels from
// the clip's left edge, at `pxPerSec` timeline pixels per second. Each bar
// takes the loudest peak of the source passage it covers: the clip's trim, its
// edit's cuts and its speed decide which passage that is.
export function clipWaveBars(clip, peaks, { pxPerSec, step = 2, perSecond = PEAKS_PER_SEC } = {}) {
  if (!peaks || peaks.length === 0 || !(pxPerSec > 0) || !(step > 0)) {
    return [];
  }
  const width = clipDuration(clip) * pxPerSec;
  const last = peaks.length - 1;
  // The bar's right end is read half a peak (or half a bar) early: at a cut,
  // the edge itself already names the first second of the next kept passage.
  const backOff = Math.min(step / pxPerSec, 1 / perSecond) / 2;
  const bars = [];
  for (let x = 0; x < width; x += step) {
    const from = clipSourceTime(clip, clip.start + x / pxPerSec);
    const to = clipSourceTime(clip, clip.start + Math.min(width, x + step) / pxPerSec - backOff);
    const low = Math.min(last, Math.max(0, Math.floor(from * perSecond)));
    const high = Math.min(last, Math.max(low, Math.floor(to * perSecond)));
    let peak = 0;
    for (let index = low; index <= high; index += 1) {
      peak = Math.max(peak, peaks[index]);
    }
    bars.push({ x, peak });
  }
  return bars;
}
