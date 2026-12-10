/**
 * Places the tracks of a progressive window that start late where they start.
 *
 * The server writes every window with ffmpeg's `delay_moov`: a track that
 * starts after the others (the picture of a window entered between two
 * frames, the sound of a source that starts late) begins with an empty edit,
 * an `elst` entry whose media time is -1, lasting until the track starts.
 * Chromium's Media Source Extensions ignore an edit list of more than one
 * entry: such a track was placed at the start of the window, early by the
 * length of its empty edit, and out of time with the other track.
 *
 * `alignLateTracks` removes the empty entries from the header and adds their
 * length to the decode time (`tfdt`) of every fragment of the track. Any
 * reader presents the result as the original. The entry left, where the media
 * of the track starts (the AAC priming, the delay of the B-frames), is one
 * Chromium applies, as for a track that starts on time.
 *
 * Pure ES module: no DOM global is touched, so the Node unit tests can load it.
 */

import { childBoxes, findChild, readUint32 } from './mp4-init.js';

const EMPTY_EDIT = -1;
const MAX_UINT32 = 0xffffffff;
const textDecoder = new TextDecoder('latin1');

function concat(parts) {
  const joined = new Uint8Array(parts.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    joined.set(part, offset);
    offset += part.length;
  }
  return joined;
}

function viewOf(bytes) {
  return new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
}

// A box made of `parts`, the first starting with its 8-byte header, whose size
// is set to the new length.
function sized(parts) {
  const bytes = concat(parts);
  viewOf(bytes).setUint32(0, bytes.length);
  return bytes;
}

// The 32-bit field of a full box that follows its creation and modification
// times (the timescale of `mvhd` and `mdhd`, the track number of `tkhd`).
function afterDates(bytes, box) {
  return readUint32(bytes, box.body + (bytes[box.body] === 1 ? 20 : 12));
}

// The container `box` rebuilt with each child for which `replace` returns
// bytes replaced by them.
function rebuilt(bytes, box, replace) {
  const parts = [bytes.subarray(box.body - 8, box.body)];
  for (const child of childBoxes(bytes, box.body, box.end).boxes) {
    parts.push(replace(child) ?? bytes.subarray(child.body - 8, child.end));
  }
  return sized(parts);
}

/**
 * The empty edits of a track, as `{ delay, elst }`: `delay` (in the units of
 * the movie) before its media starts, `elst` the same list without them, or
 * `null` when the track does not start with an empty edit followed by its
 * media.
 */
function lateStart(bytes, elst) {
  const version = bytes[elst.body];
  const entrySize = version === 1 ? 20 : 12;
  const count = readUint32(bytes, elst.body + 4);
  const first = elst.body + 8;
  if (count < 2 || first + count * entrySize > elst.end) {
    return null;
  }
  const view = viewOf(bytes);
  const mediaTime = (at) => (version === 1 ? Number(view.getBigInt64(at + 8)) : view.getInt32(at + 4));
  const duration = (at) => (version === 1 ? Number(view.getBigUint64(at)) : view.getUint32(at));
  const last = first + (count - 1) * entrySize;
  let delay = 0;
  for (let at = first; at < last; at += entrySize) {
    if (mediaTime(at) !== EMPTY_EDIT) {
      return null;
    }
    delay += duration(at);
  }
  if (mediaTime(last) < 0) {
    return null;
  }
  const single = new Uint8Array([0, 0, 0, 1]);
  return {
    delay,
    elst: sized([bytes.subarray(elst.body - 8, elst.body + 4), single, bytes.subarray(last, last + entrySize)]),
  };
}

// Adds to the decode time of each track fragment of `moof` (a copy) the delay
// of its track.
function shiftFragment(moof, delays) {
  const view = viewOf(moof);
  for (const traf of childBoxes(moof, 8, moof.length).boxes) {
    const tfhd = traf.type === 'traf' ? findChild(moof, traf, 'tfhd') : null;
    const delay = tfhd ? delays.get(readUint32(moof, tfhd.body + 4)) : undefined;
    const tfdt = delay ? findChild(moof, traf, 'tfdt') : null;
    if (!tfdt) {
      continue;
    }
    const at = tfdt.body + 4;
    if (moof[tfdt.body] === 1) {
      view.setBigUint64(at, view.getBigUint64(at) + BigInt(delay));
    } else {
      const time = view.getUint32(at) + delay;
      if (time > MAX_UINT32) {
        throw new RangeError('fragment decode time out of range');
      }
      view.setUint32(at, time);
    }
  }
}

/**
 * Rewrites the fragments of the stream as they arrive, whatever the chunking:
 * every `moof` box is held until it is whole, then shifted; every other box
 * passes unchanged.
 */
function fragmentShifter(delays) {
  let pending = null;
  let passing = 0;
  return (chunk) => {
    const data = pending ? concat([pending, chunk]) : chunk;
    pending = null;
    const out = [];
    let offset = 0;
    while (offset < data.length) {
      if (passing > 0) {
        const step = Math.min(passing, data.length - offset);
        out.push(data.subarray(offset, offset + step));
        passing -= step;
        offset += step;
        continue;
      }
      if (data.length - offset < 8) {
        pending = data.slice(offset);
        break;
      }
      const size = readUint32(data, offset);
      const type = textDecoder.decode(data.subarray(offset + 4, offset + 8));
      if (type !== 'moof' || size < 8) {
        // Media, or a size that is not a header box's (open, 64-bit, broken):
        // the rest of the box, or of the stream, passes unchanged.
        passing = size < 8 ? Number.POSITIVE_INFINITY : size;
        continue;
      }
      if (data.length - offset < size) {
        pending = data.slice(offset);
        break;
      }
      const moof = data.slice(offset, offset + size);
      shiftFragment(moof, delays);
      out.push(moof);
      offset += size;
    }
    return concat(out);
  };
}

/**
 * The stream `head` begins with (`ftyp`, a whole `moov`, maybe the first
 * fragments) with its late tracks placed where they start, and `push`, which
 * does the same to each next chunk of the stream (it may hold back the end of
 * a fragment until the next chunk). `null` when every track starts on time:
 * the stream is appended as it is.
 *
 * @param {Uint8Array} head
 * @returns {{ head: Uint8Array, push(chunk: Uint8Array): Uint8Array } | null}
 */
export function alignLateTracks(head) {
  const moov = childBoxes(head, 0, head.length).boxes.find((box) => box.type === 'moov');
  const mvhd = moov ? findChild(head, moov, 'mvhd') : null;
  const movieScale = mvhd ? afterDates(head, mvhd) : 0;
  if (movieScale === 0) {
    return null;
  }
  const delays = new Map();
  const traks = new Map();
  for (const trak of childBoxes(head, moov.body, moov.end).boxes) {
    const tkhd = trak.type === 'trak' ? findChild(head, trak, 'tkhd') : null;
    const mdia = tkhd ? findChild(head, trak, 'mdia') : null;
    const mdhd = mdia ? findChild(head, mdia, 'mdhd') : null;
    const edts = mdhd ? findChild(head, trak, 'edts') : null;
    const elst = edts ? findChild(head, edts, 'elst') : null;
    const late = elst ? lateStart(head, elst) : null;
    // In the units of the track: the decode times of its fragments.
    const delay = late ? Math.round((late.delay * afterDates(head, mdhd)) / movieScale) : 0;
    if (delay > 0) {
      delays.set(afterDates(head, tkhd), delay);
      traks.set(trak.body, rebuilt(head, trak, (child) => (child.body === edts.body ? rebuilt(head, edts, (entry) => (entry.body === elst.body ? late.elst : null)) : null)));
    }
  }
  if (delays.size === 0) {
    return null;
  }
  const push = fragmentShifter(delays);
  const header = rebuilt(head, moov, (child) => traks.get(child.body) ?? null);
  return {
    head: concat([head.subarray(0, moov.body - 8), header, push(head.subarray(moov.end))]),
    push,
  };
}
