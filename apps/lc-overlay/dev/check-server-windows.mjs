#!/usr/bin/env node
/**
 * Plays the windows of the server's own pipeline through the overlay's real
 * readers, the other half of the contract that
 * `crates/lc-media/tests/window_form_ffmpeg.rs` checks on the server side.
 *
 * That test writes its windows, and where each may place its tracks
 * (`windows.json`, see `readEntry`: `[low, high]` seconds for each edge of
 * `vide` and `soun`, and for how long after its picture its sound starts, or
 * why it does not check the dates of a window), into the folder that
 * `LC_WINDOW_FORMS_DIR` names; the `media-ffmpeg` workflow then runs this
 * script on it, with production's ffmpeg. A window whose entry is not one of
 * those fails, as a window that plays out of place does. For each window:
 *
 * - `sourceBufferType` takes it as a fragmented MP4 with a picture and a sound,
 *   whatever was received after its header, and waits while the header is
 *   still arriving;
 * - appended as the player appends it (`sourceBufferType` until the header is
 *   whole, then `appendedStream`, on chunks that end anywhere), no empty edit
 *   is left, and each track starts and ends where the edit lists of the window
 *   place it: its empty edits, then the media time of the edit that starts it,
 *   which Chromium subtracts;
 * - there, each track is within the bounds the server side gives it, and so is
 *   how long after its picture its sound starts.
 *
 * The dates come from the boxes of the window, not from ffprobe: the check
 * does not depend on how a version of ffmpeg reads them.
 *
 * Usage: node apps/lc-overlay/dev/check-server-windows.mjs <folder>
 */

import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { childBoxes, findChild, readUint32, sourceBufferType } from '../web/app/core/mp4-init.js';
import { appendedStream } from '../web/app/core/mp4-timeline.js';

// Rounding of the delay the overlay converts into the units of a track.
const TOLERANCE_SEC = 0.001;
// Chunks appended after the first read, and where that read ends around the
// `moov`: neither on a box boundary.
const CHUNK = 1009;
const HEAD_PAST_MOOV = 7;
const textDecoder = new TextDecoder('latin1');
// The player's own readers; a test gives others.
const PLAYER = { sourceBufferType, appendedStream };

function concat(parts) {
  const joined = new Uint8Array(parts.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    joined.set(part, offset);
    offset += part.length;
  }
  return joined;
}

// The boxes of the stream, their size in 32 or 64 bits.
export function topBoxes(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const boxes = [];
  let offset = 0;
  while (offset < bytes.length) {
    let size = readUint32(bytes, offset);
    let header = 8;
    if (size === 1) {
      size = Number(view.getBigUint64(offset + 8));
      header = 16;
    }
    if (size < header || offset + size > bytes.length) {
      throw new Error(`the box at byte ${offset} does not fit (size ${size})`);
    }
    boxes.push({ type: textDecoder.decode(bytes.subarray(offset + 4, offset + 8)), body: offset + header, end: offset + size });
    offset += size;
  }
  return boxes;
}

// The 32-bit field of a full box after its creation and modification dates.
function afterDates(bytes, box) {
  return readUint32(bytes, box.body + (bytes[box.body] === 1 ? 20 : 12));
}

function children(bytes, parent, type) {
  return childBoxes(bytes, parent.body, parent.end).boxes.filter((child) => child.type === type);
}

// The entries of the edit list of a track: duration (units of the movie) and
// media time.
function edits(bytes, trak) {
  const edts = findChild(bytes, trak, 'edts');
  const elst = edts ? findChild(bytes, edts, 'elst') : null;
  if (!elst) {
    return [];
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const wide = bytes[elst.body] === 1;
  const size = wide ? 20 : 12;
  const entries = [];
  for (let index = 0; index < readUint32(bytes, elst.body + 4); index += 1) {
    const at = elst.body + 8 + index * size;
    entries.push(
      wide
        ? { duration: Number(view.getBigUint64(at)), mediaTime: Number(view.getBigInt64(at + 8)) }
        : { duration: readUint32(bytes, at), mediaTime: view.getInt32(at + 4) },
    );
  }
  return entries;
}

// Where the edit list of a track places its media, as the file says: after
// its empty edits (media time -1), from the media time of the edit after them.
export function fileEdit(entries, movieScale, trackScale) {
  const empty = entries.filter((entry) => entry.mediaTime === -1);
  const media = entries.slice(empty.length);
  if (media.length > 1 || media.some((entry) => entry.mediaTime < 0)) {
    throw new Error(`an edit list of ${entries.length} edits`);
  }
  const delay = empty.reduce((total, entry) => total + entry.duration, 0);
  return { delay: (delay * trackScale) / movieScale, mediaTime: media[0]?.mediaTime ?? 0 };
}

// Where Chromium places the media of a track: it subtracts the media time of
// an edit list of one edit. An empty edit left, or more than one edit, is an
// error.
export function chromiumEdit(entries) {
  if (entries.length > 1 || entries.some((entry) => entry.mediaTime < 0)) {
    const times = entries.map((entry) => entry.mediaTime).join(', ');
    throw new Error(`a track keeps an edit list of ${entries.length} edits, media times ${times}`);
  }
  return { delay: 0, mediaTime: entries[0]?.mediaTime ?? 0 };
}

/**
 * Where each track of a fragmented stream starts and ends, its edit list read
 * as `placed` reads it: seconds by handler (`vide`, `soun`).
 */
export function trackSpans(bytes, placed) {
  const top = topBoxes(bytes);
  const moov = top.find((box) => box.type === 'moov');
  const movieScale = afterDates(bytes, findChild(bytes, moov, 'mvhd'));
  const mvex = findChild(bytes, moov, 'mvex');
  const durations = new Map(children(bytes, mvex, 'trex').map((trex) => [readUint32(bytes, trex.body + 4), readUint32(bytes, trex.body + 12)]));
  const tracks = new Map();
  for (const trak of children(bytes, moov, 'trak')) {
    const mdia = findChild(bytes, trak, 'mdia');
    const hdlr = findChild(bytes, mdia, 'hdlr');
    const scale = afterDates(bytes, findChild(bytes, mdia, 'mdhd'));
    tracks.set(afterDates(bytes, findChild(bytes, trak, 'tkhd')), {
      handler: textDecoder.decode(bytes.subarray(hdlr.body + 8, hdlr.body + 12)),
      scale,
      edit: placed(edits(bytes, trak), movieScale, scale),
      start: Number.POSITIVE_INFINITY,
      end: Number.NEGATIVE_INFINITY,
    });
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  for (const moof of top.filter((box) => box.type === 'moof')) {
    for (const traf of children(bytes, moof, 'traf')) {
      const tfhd = findChild(bytes, traf, 'tfhd');
      const tfhdFlags = readUint32(bytes, tfhd.body) & 0xffffff;
      const id = readUint32(bytes, tfhd.body + 4);
      const track = tracks.get(id);
      // Optional fields after the track number: base data offset (8 bytes),
      // sample description (4), then the default duration.
      const durationAt = tfhd.body + 8 + (tfhdFlags & 0x1 ? 8 : 0) + (tfhdFlags & 0x2 ? 4 : 0);
      const defaultDuration = tfhdFlags & 0x8 ? readUint32(bytes, durationAt) : durations.get(id);
      const tfdt = findChild(bytes, traf, 'tfdt');
      let decode = bytes[tfdt.body] === 1 ? Number(view.getBigUint64(tfdt.body + 4)) : readUint32(bytes, tfdt.body + 4);
      for (const trun of children(bytes, traf, 'trun')) {
        const version = bytes[trun.body];
        const flags = readUint32(bytes, trun.body) & 0xffffff;
        const count = readUint32(bytes, trun.body + 4);
        let at = trun.body + 8 + (flags & 0x1 ? 4 : 0) + (flags & 0x4 ? 4 : 0);
        for (let sample = 0; sample < count; sample += 1) {
          let duration = defaultDuration;
          if (flags & 0x100) {
            duration = readUint32(bytes, at);
            at += 4;
          }
          at += (flags & 0x200 ? 4 : 0) + (flags & 0x400 ? 4 : 0);
          let offset = 0;
          if (flags & 0x800) {
            offset = version === 1 ? view.getInt32(at) : readUint32(bytes, at);
            at += 4;
          }
          const presented = decode + offset + track.edit.delay - track.edit.mediaTime;
          track.start = Math.min(track.start, presented);
          track.end = Math.max(track.end, presented + duration);
          decode += duration;
        }
      }
    }
  }
  return Object.fromEntries([...tracks.values()].map((track) => [track.handler, { start: track.start / track.scale, end: track.end / track.scale }]));
}

/**
 * The stream as the player appends it, read first up to `firstRead` bytes,
 * then in chunks: the header kept until `sourceBufferType` knows its type,
 * then through `appendedStream`.
 */
export function played(bytes, firstRead, readers = PLAYER) {
  let head = null;
  let stream = null;
  const parts = [];
  for (let at = 0; at < bytes.length; ) {
    const end = at === 0 ? firstRead : Math.min(at + CHUNK, bytes.length);
    const chunk = bytes.subarray(at, end);
    at = end;
    if (stream) {
      parts.push(stream.next(chunk));
      continue;
    }
    head = head ? concat([head, chunk]) : chunk;
    if (readers.sourceBufferType('video/mp4', head) !== null) {
      stream = readers.appendedStream(head);
      parts.push(stream.first);
    }
  }
  if (!stream) {
    throw new Error('the header never became whole');
  }
  return concat(parts);
}

const within = (value, [low, high]) => value >= low - 1e-9 && value <= high + 1e-9;
const range = ([low, high]) => `${low.toFixed(4)}..${high.toFixed(4)}`;

/**
 * What is wrong when the overlay plays the window `bytes`, which `expected`
 * bounds as `windows.json` says (`null`: its dates are not checked).
 * `readers`: the player's, unless a test checks that faulty ones are seen.
 */
export function checkWindow(bytes, expected, readers = PLAYER) {
  return examine(bytes, expected, readers).wrong;
}

// What is wrong with the window `bytes` (`wrong`), and how much of it is a
// track out of its bounds (`outside`).
function examine(bytes, expected, readers = PLAYER) {
  const wrong = [];
  let outside = 0;
  const moovEnd = topBoxes(bytes).find((box) => box.type === 'moov')?.end;
  if (!moovEnd) {
    return { wrong: ['no `moov`'], outside };
  }
  for (const length of [0, 8, moovEnd - 1]) {
    const type = readers.sourceBufferType('video/mp4', bytes.subarray(0, length));
    if (type !== null) {
      wrong.push(`${length} bytes: ${JSON.stringify(type)} before the whole header`);
    }
  }
  const received = [bytes.length];
  for (let length = moovEnd; length < bytes.length; length += CHUNK) {
    received.push(length);
  }
  for (const length of received) {
    const type = readers.sourceBufferType('video/mp4', bytes.subarray(0, length));
    if (typeof type !== 'string' || !/^video\/mp4; codecs="avc1\.[0-9a-f]{6},mp4a\.40\.2"$/.test(type)) {
      wrong.push(`${length} bytes: ${JSON.stringify(type)}, not a picture and a sound`);
      break;
    }
  }
  let file;
  try {
    file = trackSpans(bytes, fileEdit);
  } catch (error) {
    return { wrong: [...wrong, error.message], outside };
  }
  for (const firstRead of [moovEnd - 1, Math.min(moovEnd + HEAD_PAST_MOOV, bytes.length), bytes.length]) {
    const read = `first read of ${firstRead} bytes`;
    let spans;
    try {
      spans = trackSpans(played(bytes, firstRead, readers), chromiumEdit);
    } catch (error) {
      wrong.push(`${read}: ${error.message}`);
      continue;
    }
    for (const handler of ['vide', 'soun']) {
      const [got, placed] = [spans[handler], file[handler]];
      if (!got || !placed) {
        wrong.push(`${read}: no \`${handler}\` track`);
        continue;
      }
      for (const edge of ['start', 'end']) {
        if (Math.abs(got[edge] - placed[edge]) > TOLERANCE_SEC) {
          wrong.push(`${read}: \`${handler}\` ${edge} ${got[edge].toFixed(4)} s, where its edit list places it ${placed[edge].toFixed(4)} s`);
        }
        const bounds = expected?.[handler]?.[edge];
        if (bounds && !within(got[edge], bounds)) {
          wrong.push(`${read}: \`${handler}\` ${edge} ${got[edge].toFixed(4)} s, not within ${range(bounds)} s`);
          outside += 1;
        }
      }
    }
    if (expected?.gap && spans.vide && spans.soun) {
      const gap = spans.soun.start - spans.vide.start;
      if (!within(gap, expected.gap)) {
        wrong.push(`${read}: the sound starts ${gap.toFixed(4)} s after the picture, not within ${range(expected.gap)} s`);
        outside += 1;
      }
    }
  }
  return { wrong, outside };
}

const isObject = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
const keysOf = (object) => Object.keys(object).sort();
const hasKeys = (value, keys) => isObject(value) && keysOf(value).join() === [...keys].sort().join();
const isPair = (value) => Array.isArray(value) && value.length === 2 && value.every(Number.isFinite) && value[0] <= value[1];
// `{ keys }` for an object, else the JSON of `value`.
const shown = (value) => (isObject(value) ? `{ ${keysOf(value).join(', ')} }` : JSON.stringify(value));

/**
 * A window of `windows.json`, as `manifest_entry` writes it in
 * `crates/lc-media/tests/window_form_ffmpeg.rs` (the fixture
 * `apps/lc-overlay/dev/tests/fixtures/server-windows.json` holds one of each):
 * its `file`, its name (`window`), and either `expected`, where its tracks may
 * be (`vide` and `soun`, each a `start` and an `end`, and `gap`, each
 * `[low, high]`), or `undated`, why its dates are not checked. Gives
 * `{ file, name, expected }`, `{ file, name, undated }`, or `{ wrong }` for
 * anything else: bounds left out or renamed are not taken for no bounds.
 */
export function readEntry(entry) {
  const dated = hasKeys(entry, ['file', 'window', 'expected']);
  if (!dated && !hasKeys(entry, ['file', 'window', 'undated'])) {
    return { wrong: `${shown(entry)}, not { expected, file, window } or { file, undated, window }` };
  }
  const { file, window: name } = entry;
  if (typeof file !== 'string' || typeof name !== 'string') {
    return { wrong: `file ${JSON.stringify(file)} and window ${JSON.stringify(name)}, not two names` };
  }
  if (!dated) {
    const { undated } = entry;
    return typeof undated === 'string' && undated.trim() !== ''
      ? { file, name, undated }
      : { wrong: `undated ${JSON.stringify(undated)}, not why its dates are not checked` };
  }
  const { expected } = entry;
  if (!hasKeys(expected, ['vide', 'soun', 'gap'])) {
    return { wrong: `expected is ${shown(expected)}, not { gap, soun, vide }` };
  }
  for (const handler of ['vide', 'soun']) {
    if (!hasKeys(expected[handler], ['start', 'end'])) {
      return { wrong: `expected.${handler} is ${shown(expected[handler])}, not { end, start }` };
    }
    for (const edge of ['start', 'end']) {
      if (!isPair(expected[handler][edge])) {
        return { wrong: `expected.${handler}.${edge} is ${shown(expected[handler][edge])}, not [low, high]` };
      }
    }
  }
  if (!isPair(expected.gap)) {
    return { wrong: `expected.gap is ${shown(expected.gap)}, not [low, high]` };
  }
  return { file, name, expected };
}

/** Checks the windows of `folder`: the exit code of the script. */
export function main(folder) {
  if (!folder) {
    console.error('usage: node apps/lc-overlay/dev/check-server-windows.mjs <folder>');
    return 2;
  }
  const { windows } = JSON.parse(readFileSync(join(folder, 'windows.json'), 'utf8'));
  if (!Array.isArray(windows) || windows.length === 0) {
    console.error(`${folder}: no window to play`);
    return 1;
  }
  const count = { placed: 0, dated: 0, within: 0, undated: 0, unreadable: 0 };
  windows.forEach((entry, index) => {
    const window = readEntry(entry);
    if (window.wrong) {
      count.unreadable += 1;
      console.log(`FAILED window ${index}: ${window.wrong}`);
      return;
    }
    const { wrong, outside } = examine(new Uint8Array(readFileSync(join(folder, window.file))), window.expected ?? null);
    count.placed += wrong.length === outside ? 1 : 0;
    if (window.expected) {
      count.dated += 1;
      count.within += wrong.length === 0 ? 1 : 0;
    } else {
      count.undated += 1;
    }
    if (wrong.length === 0) {
      console.log(`ok ${window.name}${window.expected ? '' : ` (dates not checked: ${window.undated})`}`);
    } else {
      console.log(`FAILED ${window.name} (${window.file}):\n  ${wrong.join('\n  ')}`);
    }
  });
  console.log(
    `placed: ${count.placed}/${windows.length} windows where their edit lists place them; ` +
      `dated: ${count.within}/${count.dated} also within the bounds of their source; ` +
      `not dated: ${count.undated}; unreadable bounds: ${count.unreadable}`,
  );
  // Every window placed, and each dated one within its bounds.
  return count.placed === windows.length && count.within === count.dated ? 0 : 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = main(process.argv[2]);
}
