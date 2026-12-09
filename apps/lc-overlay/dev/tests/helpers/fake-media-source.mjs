// Fakes of what the progressive player uses from the page: a media element,
// Media Source Extensions, `fetch` with streamed bodies and timers. Media
// bytes carry the span they cover (`mediaChunk`): the fake source buffer adds
// that span, moved by its `timestampOffset`, to what it holds, as a browser
// does once it parsed the fragments.

import { readFileSync } from 'node:fs';

/** Header (`ftyp` + `moov`) of a fragmented H.264 + AAC stream. */
export const FRAGMENTED_HEAD = new Uint8Array(
  readFileSync(new URL('../../fixtures/progressive-av-head.mp4', import.meta.url)),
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
 * bytes cannot be parsed: the append fails with an `error` event.
 */
export function mediaChunk(startSec, endSec, { partial = false, broken = false } = {}) {
  const bytes = new Uint8Array(16);
  spans.set(bytes, { startSec, endSec, partial, broken });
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

export class FakeSourceBuffer extends Emitter {
  constructor(mediaSource, type) {
    super();
    this.mediaSource = mediaSource;
    this.type = type;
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
    return timeRanges(this.ranges);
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
    queueMicrotask(() => {
      if (span && span.broken) {
        this.updating = false;
        this.dispatch('error');
        this.dispatch('updateend');
        return;
      }
      if (span) {
        this.ranges = addSpan(this.ranges, this.offset + span.startSec, this.offset + span.endSec);
        this.parsing = span.partial;
      }
      this.updating = false;
      this.dispatch('updateend');
      // The first bytes appended tell the element its metadata.
      const element = this.mediaSource.element;
      if (element && element.readyState === 0) {
        element.loadMetadata();
      }
    });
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
    queueMicrotask(() => {
      this.ranges = removeSpan(this.ranges, start, end);
      this.updating = false;
      this.dispatch('updateend');
    });
  }

  /** What a browser drops by itself to make room. */
  evict(start, end) {
    this.ranges = removeSpan(this.ranges, start, end);
  }

  abort() {
    if (this.mediaSource.readyState !== 'open') {
      throw new Error('InvalidStateError: abort');
    }
    this.aborts += 1;
    this.parsing = false;
  }
}

export function createFakeEnv({ supported = true } = {}) {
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
      const buffer = new FakeSourceBuffer(this, type);
      this.sourceBuffers.push(buffer);
      return buffer;
    }

    endOfStream() {
      if (this.readyState !== 'open') {
        this.refusedCalls.push(`endOfStream while ${this.readyState}`);
        throw new Error('InvalidStateError: endOfStream');
      }
      this.readyState = 'ended';
      this.endOfStreamCalls += 1;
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
    }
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
