// Elapsed time and progress of the media being played. Pure, so the fast tick
// can update the queue card in place instead of rebuilding the view (which used
// to close the history and drop keyboard focus).

import { formatDuration } from './format.js';

// The queue payload carries the played duration exactly, in centiseconds
// (`durationCs`, an integer), alongside the rounded `durationSec` a historical
// server sends alone. Same priority as the overlay renderer: the exact value
// wins when it is a positive integer, `durationSec` is the fallback.
export function queueDurationSec(playing) {
  const durationCs = playing && playing.durationCs;
  if (Number.isInteger(durationCs) && durationCs > 0) {
    return durationCs / 100;
  }
  const durationSec = Number(playing && playing.durationSec);
  return Number.isFinite(durationSec) && durationSec > 0 ? durationSec : 0;
}

// `pause` is the shared pause snapshot: `{ paused, remainingMs }`. While it is
// active the server froze playback on every overlay and `startedAt` still
// points at the original start, so a wall-clock reading would keep advancing.
// The frozen remaining time is authoritative: it is the position the server
// will resume from.
export function queueClock(playing, now = Date.now(), pause = null) {
  const started = playing && playing.startedAt ? new Date(playing.startedAt).getTime() : null;
  const anchored = Number.isFinite(started);
  const duration = queueDurationSec(playing);
  const paused = Boolean(pause && pause.paused);
  const remainingMs = pause && pause.remainingMs;
  let elapsed;
  if (paused && Number.isFinite(remainingMs)) {
    const remaining = Math.min(duration, Math.max(0, remainingMs / 1000));
    elapsed = Math.max(0, duration - remaining);
  } else {
    elapsed = anchored ? Math.max(0, (now - started) / 1000) : 0;
  }
  const shown = Math.min(elapsed, duration);
  const ratio = duration > 0 ? Math.min(1, elapsed / duration) : 0;
  return {
    text: `${formatDuration(shown) || '0:00'} / ${formatDuration(duration) || '0:00'}`,
    ratio,
    // Exact, unrounded timings: the progress bar animates over the real
    // duration instead of stepping by whole percentage points on every tick.
    elapsed,
    duration,
    anchored,
  };
}

// Margin after the media end before the queue is read again, so the server
// has finished releasing the job (see `scheduleQueueEndRefresh`).
export const QUEUE_END_REFRESH_MARGIN_MS = 1500;

// End-of-media timing for the automatic queue refresh. The refresh and the
// countdown resolve the duration the same way: `durationCs` when the server
// sends it, `durationSec` otherwise.
export function queueEndTiming(playing, now = Date.now()) {
  const started = playing && playing.startedAt ? new Date(playing.startedAt).getTime() : NaN;
  const duration = queueDurationSec(playing);
  if (!Number.isFinite(started) || duration <= 0) {
    return null;
  }
  const endAtMs = started + duration * 1000;
  return { endAtMs, remainingMs: endAtMs - now };
}

// On resume the server shifts `startedAt` by the paused time, but the board
// only learns it with the next fresh read. Anchor a local copy at the frozen
// position so the bar can start moving at once instead of staying still until
// the read lands and then jumping forward by the read latency.
export function resumedPlaying(playing, elapsed, now = Date.now()) {
  if (!playing || !Number.isFinite(elapsed)) {
    return playing;
  }
  return { ...playing, startedAt: new Date(now - elapsed * 1000).toISOString() };
}
