// Fakes of what the progressive player uses from the page: a media element,
// Media Source Extensions, `fetch` with streamed bodies and timers. Media
// bytes carry the span they cover (`mediaChunk`): the fake source buffer adds
// that span, moved by its `timestampOffset`, to what it holds, as a browser
// does once it parsed the fragments.
//
// With `parseMp4`, the buffer reads real fragmented MP4 bytes instead, the way
// Chromium places them: an edit list of one entry moves its track back by its
// media time, a longer one is ignored (an empty edit included), and what the
// buffer holds is what every track holds.

import { readFileSync } from 'node:fs';

/** Header (`ftyp` + `moov`) of a fragmented H.264 + AAC stream. */
export const FRAGMENTED_HEAD = new Uint8Array(
  readFileSync(new URL('../../fixtures/progressive-av-head.mp4', import.meta.url)),
);
/**
 * Whole windows written by ffmpeg with the server's flags (see
 * `mp4-timeline.test.mjs`): a sound that starts late, a picture that starts
 * late, a window entered between two frames.
 */
export const SOUND_LATE_WINDOW = new Uint8Array(
  readFileSync(new URL('../../fixtures/progressive-sound-late.mp4', import.meta.url)),
);
export const PICTURE_LATE_WINDOW = new Uint8Array(
  readFileSync(new URL('../../fixtures/progressive-picture-late.mp4', import.meta.url)),
);
export const SEEK_WINDOW = new Uint8Array(
  readFileSync(new URL('../../fixtures/progressive-seek-window.mp4', import.meta.url)),
);
/** Header of a plain MP4 (the complete file of a ready media). */
export const PLAIN_HEAD = new Uint8Array(
  readFileSync(new URL('../../fixtures/sample.mp4', import.meta.url)).subarray(0, 4442),
);

const spans = new WeakMap();

/**
 * Bytes of media covering `[startSec, endSec]` of the window. A `partial`
 * chunk stops inside a fragment: the buffer then refuses a new offset until
 * `abort()`, as a browser in the middle of a media segment does. `broken`
 * bytes cannot be parsed: the append fails with an `error` event. `more`:
 * other `[startSec, endSec]` the same bytes cover, past a part missing.
 */
export function mediaChunk(startSec, endSec, { partial = false, broken = false, more = [] } = {}) {
  const bytes = new Uint8Array(16);
  spans.set(bytes, { startSec, endSec, partial, broken, more });
  return bytes;
}

export async function flush(rounds = 12) {
  for (let index = 0; index < rounds; index += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

class Emitter {
  constructor() {
    this.listeners = {};
  }

  addEventListener(name, handler, options) {
    const once = Boolean(options && options.once);
    (this.listeners[name] ||= []).push({ handler, once });
  }

  removeEventListener(name, handler) {
    this.listeners[name] = (this.listeners[name] || []).filter((entry) => entry.handler !== handler);
  }

  dispatch(name) {
    for (const entry of [...(this.listeners[name] || [])]) {
      if (entry.once) {
        this.removeEventListener(name, entry.handler);
      }
      entry.handler({ type: name, target: this });
    }
  }

  listenerCount(name) {
    return (this.listeners[name] || []).length;
  }
}

// A `TimeRanges`: like the browser's, it throws for an index out of range.
export function timeRanges(ranges) {
  const at = (index, side) => {
    if (!(index >= 0 && index < ranges.length)) {
      throw new RangeError(`IndexSizeError: ${index}`);
    }
    return ranges[index][side];
  };
  return {
    length: ranges.length,
    start: (index) => at(index, 0),
    end: (index) => at(index, 1),
  };
}

function addSpan(ranges, start, end) {
  const next = [...ranges, [start, end]].sort((a, b) => a[0] - b[0]);
  const merged = [];
  for (const range of next) {
    const last = merged[merged.length - 1];
    if (last && range[0] <= last[1] + 1e-6) {
      last[1] = Math.max(last[1], range[1]);
    } else {
      merged.push([...range]);
    }
  }
  return merged;
}

function removeSpan(ranges, start, end) {
  const kept = [];
  for (const [rangeStart, rangeEnd] of ranges) {
    if (rangeEnd <= start || rangeStart >= end) {
      kept.push([rangeStart, rangeEnd]);
      continue;
    }
    if (rangeStart < start) {
      kept.push([rangeStart, start]);
    }
    if (rangeEnd > end) {
      kept.push([end, rangeEnd]);
    }
  }
  return kept;
}

function u32(bytes, at) {
  return new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).getUint32(at);
}

// Whole child boxes of `[start, end)`, as `{ type, body, end }`.
function boxes(bytes, start, end) {
  const found = [];
  for (let at = start; at + 8 <= end; ) {
    const size = u32(bytes, at);
    if (size < 8 || at + size > end) {
      break;
    }
    found.push({ type: String.fromCharCode(...bytes.subarray(at + 4, at + 8)), body: at + 8, end: at + size });
    at += size;
  }
  return found;
}

function child(bytes, parent, type) {
  return boxes(bytes, parent.body, parent.end).find((box) => box.type === type) || null;
}

// A full box field after the creation and modification dates.
function afterDates(bytes, box) {
  return u32(bytes, box.body + (bytes[box.body] === 1 ? 20 : 12));
}

function intersect(first, second) {
  const out = [];
  for (const [firstStart, firstEnd] of first) {
    for (const [secondStart, secondEnd] of second) {
      const start = Math.max(firstStart, secondStart);
      const end = Math.min(firstEnd, secondEnd);
      if (end > start) {
        out.push([start, end]);
      }
    }
  }
  return out;
}

function readTracks(buffer, data, moov) {
  const defaults = new Map();
  const mvex = child(data, moov, 'mvex');
  for (const trex of mvex ? boxes(data, mvex.body, mvex.end) : []) {
    defaults.set(u32(data, trex.body + 4), u32(data, trex.body + 12));
  }
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  for (const trak of boxes(data, moov.body, moov.end).filter((box) => box.type === 'trak')) {
    const id = afterDates(data, child(data, trak, 'tkhd'));
    const scale = afterDates(data, child(data, child(data, trak, 'mdia'), 'mdhd'));
    const edts = child(data, trak, 'edts');
    const elst = edts ? child(data, edts, 'elst') : null;
    let shift = 0;
    if (elst && u32(data, elst.body + 4) === 1) {
      shift = Math.max(0, data[elst.body] === 1 ? Number(view.getBigInt64(elst.body + 16)) : view.getInt32(elst.body + 12));
    }
    buffer.tracks.set(id, { scale, shift, defaultDuration: defaults.get(id) ?? 0 });
    if (!buffer.trackRanges.has(id)) {
      buffer.trackRanges.set(id, []);
    }
  }
}

function readFragment(buffer, data, moof, offsetSec) {
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  for (const traf of boxes(data, moof.body, moof.end).filter((box) => box.type === 'traf')) {
    const tfhd = child(data, traf, 'tfhd');
    const flags = u32(data, tfhd.body) & 0xffffff;
    const id = u32(data, tfhd.body + 4);
    const track = buffer.tracks.get(id);
    const durationField = tfhd.body + 8 + (flags & 0x01 ? 8 : 0) + (flags & 0x02 ? 4 : 0);
    const defaultDuration = flags & 0x08 ? u32(data, durationField) : track.defaultDuration;
    const tfdt = child(data, traf, 'tfdt');
    let time = data[tfdt.body] === 1 ? Number(view.getBigUint64(tfdt.body + 4)) : u32(data, tfdt.body + 4);
    for (const trun of boxes(data, traf.body, traf.end).filter((box) => box.type === 'trun')) {
      const runFlags = u32(data, trun.body) & 0xffffff;
      let field = trun.body + 8 + (runFlags & 0x01 ? 4 : 0) + (runFlags & 0x04 ? 4 : 0);
      for (let sample = 0; sample < u32(data, trun.body + 4); sample += 1) {
        let duration = defaultDuration;
        if (runFlags & 0x100) {
          duration = u32(data, field);
          field += 4;
        }
        field += (runFlags & 0x200 ? 4 : 0) + (runFlags & 0x400 ? 4 : 0);
        let composition = 0;
        if (runFlags & 0x800) {
          composition = data[trun.body] === 1 ? view.getInt32(field) : u32(data, field);
          field += 4;
        }
        const start = (time + composition - track.shift) / track.scale + offsetSec;
        const end = start + duration / track.scale;
        // The append window starts at zero: what comes before is cut.
        if (end > 0) {
          buffer.trackRanges.set(id, addSpan(buffer.trackRanges.get(id), Math.max(0, start), end));
        }
        time += duration;
      }
    }
  }
}

// Reads the whole `moov` and `moof` boxes of `data` into `buffer`; returns
// where the first box not whole yet begins.
function readMp4(buffer, data, offsetSec) {
  let at = 0;
  for (const box of boxes(data, 0, data.length)) {
    at = box.end;
    if (box.type === 'moov') {
      readTracks(buffer, data, box);
    } else if (box.type === 'moof') {
      readFragment(buffer, data, box, offsetSec);
    }
  }
  return at;
}

export class FakeSourceBuffer extends Emitter {
  constructor(mediaSource, type, { parseMp4 = false } = {}) {
    super();
    this.mediaSource = mediaSource;
    this.type = type;
    this.parseMp4 = parseMp4;
    // Real MP4 bytes: the tracks of the header, what each holds, and the
    // bytes of a box not whole yet.
    this.tracks = new Map();
    this.trackRanges = new Map();
    this.pending = new Uint8Array(0);
    // `holdUpdates`: appends and removals complete only when the test calls
    // `release()`;
    // `holdUpdateEnd`: they complete, but say so only then.
    this.holdUpdateEnd = false;
    this.holdUpdates = false;
    this.held = [];
    this.ranges = [];
    this.updating = false;
    this.offset = 0;
    this.offsets = [];
    this.parsing = false;
    this.aborts = 0;
    this.appends = [];
    this.removals = [];
    // Seconds the buffer can hold, like the memory budget of a browser.
    this.capacitySec = Number.POSITIVE_INFINITY;
  }

  get buffered() {
    if (!this.parseMp4) {
      return timeRanges(this.ranges);
    }
    const tracks = [...this.trackRanges.values()];
    return timeRanges(tracks.length === 0 ? [] : tracks.reduce(intersect));
  }

  /** What track `id` of the real MP4 bytes holds. */
  rangesOfTrack(id) {
    return this.trackRanges.get(id) ?? [];
  }

  /** Completes the appends held by `holdUpdates` or `holdUpdateEnd`. */
  release() {
    for (const complete of this.held.splice(0)) {
      queueMicrotask(complete);
    }
  }

  get timestampOffset() {
    return this.offset;
  }

  set timestampOffset(value) {
    if (this.updating || this.parsing) {
      throw new Error('InvalidStateError: updating or inside a media segment');
    }
    if (this.mediaSource.readyState === 'ended') {
      this.mediaSource.readyState = 'open';
    }
    this.offset = value;
    this.offsets.push(value);
  }

  heldSec() {
    return this.ranges.reduce((total, [start, end]) => total + end - start, 0);
  }

  appendBuffer(bytes) {
    if (this.updating || this.mediaSource.readyState !== 'open') {
      throw new Error('InvalidStateError: append');
    }
    const span = spans.get(bytes);
    if (span && this.heldSec() + (span.endSec - span.startSec) > this.capacitySec + 1e-6) {
      const error = new Error('quota');
      error.name = 'QuotaExceededError';
      throw error;
    }
    this.updating = true;
    this.appends.push({ bytes, offset: this.offset });
    const offsetSec = this.offset;
    const complete = () => {
      if (span && span.broken) {
        // The browser ends the stream itself with a decode error.
        this.updating = false;
        this.mediaSource.endOfStream('decode');
        this.dispatch('error');
        this.dispatch('updateend');
        return;
      }
      if (span) {
        for (const [startSec, endSec] of [[span.startSec, span.endSec], ...span.more]) {
          this.ranges = addSpan(this.ranges, this.offset + startSec, this.offset + endSec);
        }
        this.parsing = span.partial;
      } else if (this.parseMp4) {
        const data = new Uint8Array(this.pending.length + bytes.length);
        data.set(this.pending, 0);
        data.set(bytes, this.pending.length);
        this.pending = data.slice(readMp4(this, data, offsetSec));
        this.parsing = this.pending.length > 0;
      }
      this.updating = false;
      const ended = () => {
        this.dispatch('updateend');
        // The first bytes appended tell the element its metadata.
        const element = this.mediaSource.element;
        if (element && element.readyState === 0) {
          element.loadMetadata();
        }
      };
      // As Chromium: the ranges hold the bytes before the event that says
      // the append ended (`holdUpdateEnd`: until `release()`).
      if (this.holdUpdateEnd) {
        this.held.push(ended);
      } else {
        ended();
      }
    };
    if (this.holdUpdates) {
      this.held.push(complete);
    } else {
      queueMicrotask(complete);
    }
  }

  remove(start, end) {
    if (this.updating) {
      throw new Error('InvalidStateError: remove');
    }
    if (!(end > start)) {
      throw new TypeError('remove: the end must come after the start');
    }
    this.updating = true;
    this.removals.push([start, end]);
    const complete = () => {
      this.evict(start, end);
      this.updating = false;
      this.dispatch('updateend');
    };
    if (this.holdUpdates) {
      this.held.push(complete);
    } else {
      queueMicrotask(complete);
    }
  }

  /** What a browser drops by itself to make room. */
  evict(start, end) {
    this.ranges = removeSpan(this.ranges, start, end);
    for (const [id, ranges] of this.trackRanges) {
      this.trackRanges.set(id, removeSpan(ranges, start, end));
    }
  }

  abort() {
    if (this.mediaSource.readyState !== 'open') {
      throw new Error('InvalidStateError: abort');
    }
    this.aborts += 1;
    this.parsing = false;
    this.pending = new Uint8Array(0);
  }
}

export function createFakeEnv({ supported = true, parseMp4 = false } = {}) {
  const objectUrls = new Map();
  const revoked = [];
  const timers = [];
  const requests = [];
  let nextUrl = 0;

  class FakeMediaSource extends Emitter {
    constructor() {
      super();
      this.readyState = 'closed';
      this.sourceBuffers = [];
      this.durationValue = Number.NaN;
      this.durations = [];
      this.endOfStreamCalls = 0;
      // `endOfStream(error)` calls: the element then fails.
      this.endOfStreamErrors = [];
      // Calls the browser would refuse with an InvalidStateError.
      this.refusedCalls = [];
      FakeMediaSource.instances.push(this);
    }

    static isTypeSupported() {
      return supported;
    }

    get duration() {
      return this.durationValue;
    }

    set duration(value) {
      this.durationValue = value;
      this.durations.push(value);
    }

    open() {
      this.readyState = 'open';
      this.dispatch('sourceopen');
    }

    close() {
      if (this.readyState === 'closed') {
        return;
      }
      this.readyState = 'closed';
      this.dispatch('sourceclose');
    }

    addSourceBuffer(type) {
      const buffer = new FakeSourceBuffer(this, type, { parseMp4 });
      this.sourceBuffers.push(buffer);
      return buffer;
    }

    endOfStream(error) {
      if (this.readyState !== 'open' || this.sourceBuffers.some((buffer) => buffer.updating)) {
        this.refusedCalls.push(`endOfStream while ${this.readyState}`);
        throw new Error('InvalidStateError: endOfStream');
      }
      this.readyState = 'ended';
      if (error === undefined) {
        this.endOfStreamCalls += 1;
        return;
      }
      // A failure: the element reports it, as a network or a decode error.
      this.endOfStreamErrors.push(error);
      if (this.element) {
        this.element.error = { code: error === 'decode' ? 3 : 2 };
        this.element.dispatch('error');
      }
    }
  }
  FakeMediaSource.instances = [];

  function fetch(url, init) {
    return new Promise((resolve, reject) => {
      const signal = init && init.signal;
      const request = {
        url,
        aborted: false,
        respond(status, { contentType = 'video/mp4' } = {}) {
          const queue = [];
          let waiting = null;
          let ended = false;
          let failure = null;
          const settle = () => {
            if (!waiting) {
              return;
            }
            const pending = waiting;
            if (failure) {
              waiting = null;
              pending.reject(failure);
            } else if (queue.length > 0) {
              waiting = null;
              pending.resolve({ done: false, value: queue.shift() });
            } else if (ended) {
              waiting = null;
              pending.resolve({ done: true, value: undefined });
            }
          };
          const body = {
            cancelled: false,
            getReader() {
              return {
                read() {
                  return new Promise((resolveRead, rejectRead) => {
                    waiting = { resolve: resolveRead, reject: rejectRead };
                    settle();
                  });
                },
                cancel() {
                  body.cancelled = true;
                  return Promise.resolve();
                },
              };
            },
            cancel() {
              body.cancelled = true;
              return Promise.resolve();
            },
          };
          request.body = body;
          if (signal) {
            signal.addEventListener('abort', () => {
              const error = new Error('aborted');
              error.name = 'AbortError';
              failure = error;
              settle();
            });
          }
          resolve({
            status,
            ok: status >= 200 && status < 300,
            headers: { get: (name) => (name.toLowerCase() === 'content-type' ? contentType : null) },
            body,
          });
          return {
            push(...chunks) {
              queue.push(...chunks);
              settle();
            },
            end() {
              ended = true;
              settle();
            },
            fail(error) {
              failure = error;
              settle();
            },
          };
        },
        failNetwork() {
          reject(new TypeError('network'));
        },
      };
      if (signal) {
        signal.addEventListener('abort', () => {
          request.aborted = true;
          const error = new Error('aborted');
          error.name = 'AbortError';
          reject(error);
        });
      }
      requests.push(request);
    });
  }

  const env = {
    MediaSource: FakeMediaSource,
    URL: {
      createObjectURL(source) {
        nextUrl += 1;
        const url = `blob:fake/${nextUrl}`;
        objectUrls.set(url, source);
        return url;
      },
      revokeObjectURL(url) {
        revoked.push(url);
      },
    },
    fetch,
    AbortController,
    setTimeout(callback, delayMs) {
      const timer = { id: timers.length + 1, callback, delayMs, cleared: false };
      timers.push(timer);
      return timer.id;
    },
    clearTimeout(id) {
      const timer = timers.find((entry) => entry.id === id);
      if (timer) {
        timer.cleared = true;
      }
    },
  };

  function runTimers(delayMs) {
    for (const timer of timers.filter((entry) => !entry.cleared && !entry.ran && entry.delayMs === delayMs)) {
      timer.ran = true;
      timer.callback();
    }
  }

  return { env, objectUrls, revoked, timers, requests, runTimers, FakeMediaSource };
}

const HAVE_METADATA = 1;

export class FakeMediaElement extends Emitter {
  constructor(fake) {
    super();
    this.fake = fake;
    this.srcHistory = [];
    this.time = 0;
    this.seeks = [];
    this.readyState = 0;
    this.paused = false;
    this.ended = false;
    this.seeking = false;
    this.playCalls = 0;
    this.loadCalls = 0;
    this.style = {};
    this.mediaSource = null;
    this.error = null;
  }

  set src(value) {
    if (this.mediaSource) {
      this.mediaSource.close();
      this.mediaSource = null;
    }
    this.srcHistory.push(value);
    const source = this.fake && this.fake.objectUrls.get(value);
    if (source) {
      this.mediaSource = source;
      source.element = this;
      // `holdOpen`: the test opens the source itself (`mediaSource.open()`).
      if (!this.holdOpen) {
        queueMicrotask(() => source.open());
      }
    }
  }

  get src() {
    return this.srcHistory[this.srcHistory.length - 1];
  }

  get currentSrc() {
    return this.src || '';
  }

  get currentTime() {
    return this.time;
  }

  set currentTime(value) {
    this.time = value;
    this.seeks.push(value);
  }

  get buffered() {
    const buffer = this.mediaSource && this.mediaSource.sourceBuffers[0];
    return buffer ? buffer.buffered : timeRanges([]);
  }

  /** The first header was appended: the element knows its metadata. */
  loadMetadata() {
    this.readyState = HAVE_METADATA;
    this.dispatch('loadedmetadata');
  }

  removeAttribute(name) {
    if (name === 'src') {
      if (this.mediaSource) {
        this.mediaSource.close();
        this.mediaSource = null;
      }
      this.srcHistory.push(undefined);
      return;
    }
    delete this[name];
  }

  load() {
    this.loadCalls += 1;
  }

  play() {
    this.playCalls += 1;
    this.paused = false;
    return Promise.resolve();
  }

  pause() {
    this.paused = true;
  }
}

const HAVE_ENOUGH_DATA = 4;

/**
 * An element that plays a position only where it has media, as Chromium in
 * the middle of a media: at a position where no track has media, it waits
 * (`HAVE_METADATA`) instead of playing from the media that follows. The other
 * fake element never waits.
 */
export class WaitingMediaElement extends FakeMediaElement {
  get readyState() {
    if (!this.metadata) {
      return 0;
    }
    const buffered = this.buffered;
    for (let index = 0; index < buffered.length; index += 1) {
      if (buffered.start(index) <= this.time && this.time < buffered.end(index)) {
        return HAVE_ENOUGH_DATA;
      }
    }
    return HAVE_METADATA;
  }

  set readyState(value) {
    this.metadata = value >= HAVE_METADATA;
  }
}
