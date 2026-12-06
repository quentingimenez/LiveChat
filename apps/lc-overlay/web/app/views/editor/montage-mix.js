// Mixed preview of the montage: the sound of every lane at once.
//
// The editor shows one media element, so it could only ever play the sound of
// the clip on stage: the music on A2 was silent under the voice on A1. The mix
// decodes each source into an AudioBuffer and schedules every kept passage of
// every clip on one Web Audio clock; that clock then drives the playhead
// (montage-playback.js) and the media element only follows with the picture,
// muted.
//
// Planning (`mixPieces`, `clipMixGain`, `mixLayoutKey`) is pure. The engine
// reaches Web Audio through `createContext` and the sources through `load`,
// so it runs under node:test with a fake context (dev/tests/montage-mix.test.mjs).

import {
  clipMontageMuted,
  clipMontageVolume,
  clipPlaybackRate,
  clipRenderedTime,
  clipSourceRanges,
  clipSpeed,
  findClip,
  findSource,
} from './montage-model.js';
import { peaksFromChannels } from './montage-wave.js';

// Decoded sound kept in memory at most. Decoding is all-or-nothing: a montage
// over this budget keeps the single-element preview instead of a partial mix.
// Eight stereo tracks of two minutes at 48 kHz take 369 MB.
export const MIX_BUDGET_BYTES = 384 * 1024 * 1024;
// Scheduling ahead of the present: pieces started "now" would cut their
// first milliseconds.
const LEAD_SEC = 0.05;
// A replay this close to where the mix already is keeps the running pieces.
const SAME_SPOT_SEC = 0.05;
// A piece shorter than this is rounding noise at a clip's end.
const MIN_PIECE_SEC = 1e-6;

// Memory one decoded source takes: Web Audio keeps 32-bit float samples, at
// the context's rate. Counted as stereo, the usual case for a recording.
export function estimateDecodedBytes(durationSec, sampleRate) {
  const duration = Number(durationSec);
  if (!Number.isFinite(duration) || duration <= 0) {
    return 0;
  }
  return Math.ceil(duration * sampleRate) * 2 * 4;
}

// Gain of the clip's own edit, applied by the server when it renders the edit.
function editVolume(clip) {
  const volume = clip.edit ? Number(clip.edit.volume ?? 1) : 1;
  return Number.isFinite(volume) && volume >= 0 ? volume : 1;
}

// Linear gain the mix gives a clip: its volume and its lane's (as the recipe
// sends them), times its edit's volume. Silent when the clip, its lane or a
// solo mutes it, when its edit mutes its sound, or when it renders a GIF.
export function clipMixGain(montage, clip) {
  const edit = clip.edit || {};
  if (edit.mute || edit.output === 'gif' || clipMontageMuted(montage, clip)) {
    return 0;
  }
  return clipMontageVolume(montage, clip) * editVolume(clip);
}

// Fades of the clip's own edit, as project-time points `[second, gain]`
// joined by straight lines, or null without fades. The server fades the whole
// file the edit renders (both fades cut to half of it when they overlap),
// then the clip reads its [in, out] part at its own speed; a reversed edit
// reads that file from its end. The preview plays a reversed clip forward,
// but its fades fall where the render puts them.
export function clipFadeEnvelope(montage, clip) {
  const edit = clip.edit || {};
  let fadeIn = Math.max(0, Number(edit.fadeInSec) || 0);
  let fadeOut = Math.max(0, Number(edit.fadeOutSec) || 0);
  const source = findSource(montage, clip.source);
  if ((fadeIn <= 0 && fadeOut <= 0) || !source) {
    return null;
  }
  const total = clipRenderedTime(clip, source.durationSec);
  if (fadeIn + fadeOut > total) {
    fadeIn = Math.min(fadeIn, total / 2);
    fadeOut = Math.min(fadeOut, total / 2);
  }
  const first = edit.reverse ? total - clipRenderedTime(clip, clip.out) : clipRenderedTime(clip, clip.in);
  const speed = clipSpeed(clip);
  const at = (rendered) => clip.start + (rendered - first) / speed;
  const points = [];
  if (fadeIn > 0) {
    points.push([at(0), 0], [at(fadeIn), 1]);
  }
  if (fadeOut > 0) {
    points.push([at(total - fadeOut), 1], [at(total), 0]);
  }
  return points;
}

// Gain of an envelope at project second `time`: flat before its first point
// and after its last one, straight lines in between. The segment found always
// has `leftTime < time <= rightTime`, so it is never zero-length.
export function envelopeAt(points, time) {
  if (time <= points[0][0]) {
    return points[0][1];
  }
  for (let index = 1; index < points.length; index += 1) {
    const [rightTime, rightGain] = points[index];
    if (time <= rightTime) {
      const [leftTime, leftGain] = points[index - 1];
      return leftGain + ((time - leftTime) / (rightTime - leftTime)) * (rightGain - leftGain);
    }
  }
  return points[points.length - 1][1];
}

// What the mix plays from project second `from` on: one piece per kept
// passage of every clip still ahead, in the order they start. A piece starts
// at project second `at`, reads its source from `offset` for `duration`
// source seconds at `rate` source seconds per second, with `gain`. A passage
// already under way at `from` starts there, at the matching source sample.
// Silent clips are listed too (gain 0): unmuting one is then a gain change.
export function mixPieces(montage, from) {
  const pieces = [];
  for (const clip of montage.clips) {
    if (!findSource(montage, clip.source)) {
      continue;
    }
    const rate = clipPlaybackRate(clip);
    const gain = clipMixGain(montage, clip);
    let at = clip.start;
    for (const [low, high] of clipSourceRanges(clip)) {
      const end = at + (high - low) / rate;
      if (end > from + MIN_PIECE_SEC) {
        const skipped = Math.max(0, from - at);
        const offset = low + skipped * rate;
        pieces.push({
          clipId: clip.id,
          sourceId: clip.source,
          at: at + skipped,
          offset,
          duration: high - offset,
          rate,
          gain,
        });
      }
      at = end;
    }
  }
  // Stable: clips starting together keep the montage's order.
  return pieces.sort((left, right) => left.at - right.at);
}

// What the scheduled pieces depend on, apart from their gain: a change of
// this key needs new pieces, a volume, solo or mute change does not.
export function mixLayoutKey(montage) {
  return JSON.stringify(
    montage.clips.map((clip) => [
      clip.id,
      clip.source,
      clip.start,
      clip.in,
      clip.out,
      clip.speed,
      clip.edit ? clip.edit.speed ?? null : null,
      clip.edit ? clip.edit.segments ?? null : null,
      clip.edit ? [clip.edit.fadeInSec ?? 0, clip.edit.fadeOutSec ?? 0, Boolean(clip.edit.reverse)] : null,
    ]),
  );
}

// Sources the clips use: the only ones worth decoding.
function usedSources(montage) {
  const ids = new Set(montage.clips.map((clip) => clip.source));
  return montage.sources.filter((source) => ids.has(source.id));
}

// The mix engine.
//   prepare() -> Promise   decode every used source not decoded yet
//   ready() -> boolean     every used source is decoded (or has no sound)
//   play(projectSec) -> boolean   play from there; false when not ready
//   stop()  time() -> projectSec  running() -> boolean
//   refreshGains()         apply volume, solo and mute changes live
//   destroy()              stop and release the audio context
// `load(source, context)` resolves to the source's AudioBuffer;
// `masterGain()` is the guild's preview volume; `onPeaks(sourceId, peaks)`
// receives each decoded source's waveform; `onUnavailable()` is called once
// when the montage is too heavy to mix.
export function createMontageMix({
  montage,
  createContext,
  load,
  masterGain = () => 1,
  budgetBytes = MIX_BUDGET_BYTES,
  onPeaks = () => {},
  onUnavailable = () => {},
}) {
  let context = null;
  let master = null;
  let destroyed = false;
  let overBudget = false;
  let toldUnavailable = false;
  // sourceId -> { promise, buffer } once its decoding started; `buffer` stays
  // null for a source without decodable sound.
  const decoded = new Map();
  // Running pieces: { node, gain, clipId }; the fade gains of their clips.
  let scheduled = [];
  let fades = [];
  let scheduledKey = null;
  let running = false;
  // Project second the latest play started from, and the context time it
  // maps to. Paused: the project second reached.
  let origin = 0;
  let base = 0;

  function ensureContext() {
    if (!context) {
      context = createContext();
      master = context.createGain();
      master.gain.value = masterGain();
      master.connect(context.destination);
    }
    return context;
  }

  function sources() {
    return usedSources(montage);
  }

  function prepare() {
    if (destroyed) {
      return Promise.resolve();
    }
    const audio = ensureContext();
    const wanted = sources();
    const bytes = wanted.reduce((sum, source) => sum + estimateDecodedBytes(source.durationSec, audio.sampleRate), 0);
    overBudget = bytes > budgetBytes;
    if (overBudget) {
      if (!toldUnavailable) {
        toldUnavailable = true;
        onUnavailable();
      }
      return Promise.resolve();
    }
    // A source no clip uses any more frees its memory.
    const keep = new Set(wanted.map((source) => source.id));
    for (const id of [...decoded.keys()]) {
      if (!keep.has(id)) {
        decoded.delete(id);
      }
    }
    for (const source of wanted) {
      if (decoded.has(source.id)) {
        continue;
      }
      const entry = { buffer: null, settled: false, promise: null };
      entry.promise = Promise.resolve()
        .then(() => load(source, audio))
        .then(
          (buffer) => {
            if (destroyed || !buffer) {
              return;
            }
            entry.buffer = buffer;
            const channels = Array.from({ length: buffer.numberOfChannels }, (_, index) => buffer.getChannelData(index));
            onPeaks(source.id, peaksFromChannels(channels, buffer.sampleRate));
          },
          // No decodable sound (a silent video, an unknown codec): the clip
          // stays silent in the mix, the others still play.
          () => {},
        )
        .finally(() => {
          entry.settled = true;
        });
      decoded.set(source.id, entry);
    }
    return Promise.all(wanted.map((source) => decoded.get(source.id).promise)).then(() => {});
  }

  function ready() {
    if (destroyed || overBudget || !context) {
      return false;
    }
    return sources().every((source) => {
      const entry = decoded.get(source.id);
      return Boolean(entry && entry.settled);
    });
  }

  function time() {
    if (!running || !context) {
      return origin;
    }
    return origin + Math.max(0, context.currentTime - base);
  }

  function release() {
    for (const { node, gain } of scheduled) {
      try {
        node.stop();
      } catch {
        // Already ended on its own.
      }
      node.disconnect();
      gain.disconnect();
    }
    for (const fade of fades) {
      fade.disconnect();
    }
    scheduled = [];
    fades = [];
    scheduledKey = null;
  }

  // A clip with fades plays through its own gain, its envelope scheduled on
  // the mix clock from the moment it is heard.
  function fadeInput(clipId, from) {
    const clip = findClip(montage, clipId);
    const points = clip ? clipFadeEnvelope(montage, clip) : null;
    if (!points) {
      return master;
    }
    const fade = context.createGain();
    fade.connect(master);
    const heard = Math.max(from, clip.start);
    fade.gain.setValueAtTime(envelopeAt(points, heard), base + (heard - from));
    for (const [time, gain] of points) {
      if (time > heard) {
        fade.gain.linearRampToValueAtTime(gain, base + (time - from));
      }
    }
    fades.push(fade);
    return fade;
  }

  function stop() {
    origin = time();
    running = false;
    release();
  }

  function play(projectSec) {
    if (!ready()) {
      return false;
    }
    const from = Math.max(0, Number(projectSec) || 0);
    if (context.state === 'suspended') {
      context.resume();
    }
    const key = mixLayoutKey(montage);
    if (running && key === scheduledKey && Math.abs(time() - from) <= SAME_SPOT_SEC) {
      refreshGains();
      return true;
    }
    release();
    master.gain.value = masterGain();
    base = context.currentTime + LEAD_SEC;
    origin = from;
    // One fade gain per clip, shared by its pieces.
    const outputs = new Map();
    for (const piece of mixPieces(montage, from)) {
      const entry = decoded.get(piece.sourceId);
      if (!entry || !entry.buffer) {
        continue;
      }
      const node = context.createBufferSource();
      node.buffer = entry.buffer;
      node.playbackRate.value = piece.rate;
      node.clipId = piece.clipId;
      const gain = context.createGain();
      gain.gain.value = piece.gain;
      if (!outputs.has(piece.clipId)) {
        outputs.set(piece.clipId, fadeInput(piece.clipId, from));
      }
      node.connect(gain);
      gain.connect(outputs.get(piece.clipId));
      node.start(base + (piece.at - from), piece.offset, piece.duration);
      scheduled.push({ node, gain, clipId: piece.clipId });
    }
    scheduledKey = key;
    running = true;
    return true;
  }

  function refreshGains() {
    if (master) {
      master.gain.value = masterGain();
    }
    for (const entry of scheduled) {
      const clip = findClip(montage, entry.clipId);
      entry.gain.gain.value = clip ? clipMixGain(montage, clip) : 0;
    }
  }

  function destroy() {
    stop();
    destroyed = true;
    decoded.clear();
    if (context) {
      Promise.resolve(context.close()).catch(() => {});
    }
  }

  return {
    destroy,
    play,
    prepare,
    ready,
    refreshGains,
    running: () => running,
    stop,
    time,
  };
}
