#!/usr/bin/env node
/**
 * Plays the windows of the server's own pipeline through the overlay's real
 * readers, the other half of the contract that
 * `crates/lc-media/tests/window_form_ffmpeg.rs` checks on the server side.
 *
 * That test writes its windows, and where ffprobe reads the start and the end
 * of each track (`windows.json`), into the folder that `LC_WINDOW_FORMS_DIR`
 * names; the `media-ffmpeg` workflow then runs this script on it, with
 * production's ffmpeg. For each window:
 *
 * - `sourceBufferType` takes it as a fragmented MP4 with a picture and a sound,
 *   whatever was received after its header, and waits while the header is
 *   still arriving;
 * - after `alignLateTracks`, as the player appends it (the header with the
 *   start of the media, then chunks), no empty edit is left and each track
 *   starts and ends where ffprobe reads it. ffprobe applies the edit list of
 *   the track; Chromium applies only an edit list of one edit, whose media
 *   time it subtracts, which this script does. Only the end of the sound may
 *   come earlier, by less than its last frame, which ffprobe counts whole.
 *
 * Usage: node apps/lc-overlay/dev/check-server-windows.mjs <folder>
 */

import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import { childBoxes, findChild, readUint32, sourceBufferType } from '../web/app/core/mp4-init.js';
import { alignLateTracks } from '../web/app/core/mp4-timeline.js';

// Rounding of the dates ffprobe prints and of the delay the overlay converts.
const TOLERANCE_SEC = 0.001;
// One AAC frame of the server's sound (1024 samples at 48 kHz).
const AAC_FRAME_SEC = 1024 / 48000;
// Chunks appended after the header, and how far the header goes past the
// `moov` when the player first reads it: neither on a box boundary.
const CHUNK = 1009;
const HEAD_PAST_MOOV = 7;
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

// The boxes of the stream, their size in 32 or 64 bits.
function topBoxes(bytes) {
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

// The edit left in a track as Chromium plays it: its media time, 0 without
// one. An empty edit left, or more than one edit, is an error.
function mediaTime(bytes, trak) {
  const edts = findChild(bytes, trak, 'edts');
  const elst = edts ? findChild(bytes, edts, 'elst') : null;
  if (!elst) {
    return 0;
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const wide = bytes[elst.body] === 1;
  const count = readUint32(bytes, elst.body + 4);
  const time = wide ? Number(view.getBigInt64(elst.body + 8 + 8)) : view.getInt32(elst.body + 8 + 4);
  if (count !== 1 || time < 0) {
    throw new Error(`a track keeps an edit list of ${count} edits, media time ${time}`);
  }
  return time;
}

/**
 * Where each track of a fragmented stream starts and ends, as Chromium places
 * it: seconds by handler (`vide`, `soun`).
 */
function trackSpans(bytes) {
  const top = topBoxes(bytes);
  const moov = top.find((box) => box.type === 'moov');
  const mvex = findChild(bytes, moov, 'mvex');
  const durations = new Map(children(bytes, mvex, 'trex').map((trex) => [readUint32(bytes, trex.body + 4), readUint32(bytes, trex.body + 12)]));
  const tracks = new Map();
  for (const trak of children(bytes, moov, 'trak')) {
    const mdia = findChild(bytes, trak, 'mdia');
    const hdlr = findChild(bytes, mdia, 'hdlr');
    tracks.set(afterDates(bytes, findChild(bytes, trak, 'tkhd')), {
      handler: textDecoder.decode(bytes.subarray(hdlr.body + 8, hdlr.body + 12)),
      scale: afterDates(bytes, findChild(bytes, mdia, 'mdhd')),
      mediaTime: mediaTime(bytes, trak),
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
          const presented = decode + offset - track.mediaTime;
          track.start = Math.min(track.start, presented);
          track.end = Math.max(track.end, presented + duration);
          decode += duration;
        }
      }
    }
  }
  return Object.fromEntries([...tracks.values()].map((track) => [track.handler, { start: track.start / track.scale, end: track.end / track.scale }]));
}

// The stream as the player appends it: a head read past the `moov`, then
// chunks, each through `alignLateTracks`.
function played(bytes, headLength) {
  const aligned = alignLateTracks(bytes.subarray(0, headLength));
  if (!aligned) {
    return bytes;
  }
  const parts = [aligned.head];
  for (let at = headLength; at < bytes.length; at += CHUNK) {
    parts.push(aligned.push(bytes.subarray(at, Math.min(at + CHUNK, bytes.length))));
  }
  return concat(parts);
}

/** What is wrong when the overlay plays `bytes`, measured by ffprobe as `tracks`. */
function checkWindow(bytes, tracks) {
  const wrong = [];
  const moovEnd = topBoxes(bytes).find((box) => box.type === 'moov')?.end;
  if (!moovEnd) {
    return ['no `moov`'];
  }
  for (const length of [0, 8, moovEnd - 1]) {
    const type = sourceBufferType('video/mp4', bytes.subarray(0, length));
    if (type !== null) {
      wrong.push(`${length} bytes: ${JSON.stringify(type)} before the whole header`);
    }
  }
  const received = [bytes.length];
  for (let length = moovEnd; length < bytes.length; length += CHUNK) {
    received.push(length);
  }
  for (const length of received) {
    const type = sourceBufferType('video/mp4', bytes.subarray(0, length));
    if (typeof type !== 'string' || !/^video\/mp4; codecs="avc1\.[0-9a-f]{6},mp4a\.40\.2"$/.test(type)) {
      wrong.push(`${length} bytes: ${JSON.stringify(type)}, not a picture and a sound`);
      break;
    }
  }
  for (const headLength of [Math.min(moovEnd + HEAD_PAST_MOOV, bytes.length), bytes.length]) {
    let spans;
    try {
      spans = trackSpans(played(bytes, headLength));
    } catch (error) {
      wrong.push(`head of ${headLength} bytes: ${error.message}`);
      continue;
    }
    for (const handler of ['vide', 'soun']) {
      const [got, want] = [spans[handler], tracks[handler]];
      if (!got || !want) {
        wrong.push(`head of ${headLength} bytes: no \`${handler}\` track${got ? ' for ffprobe' : ''}`);
        continue;
      }
      for (const edge of ['start', 'end']) {
        // ffprobe counts the last sound frame whole; the container, which
        // Chromium reads, may make it shorter.
        const shorter = handler === 'soun' && edge === 'end' ? AAC_FRAME_SEC : 0;
        const gap = got[edge] - want[edge];
        if (gap > TOLERANCE_SEC || gap < -shorter - TOLERANCE_SEC) {
          wrong.push(`head of ${headLength} bytes: \`${handler}\` ${edge} ${got[edge].toFixed(4)} s, ffprobe ${want[edge].toFixed(4)} s`);
        }
      }
    }
  }
  return wrong;
}

function main(folder) {
  if (!folder) {
    console.error('usage: node apps/lc-overlay/dev/check-server-windows.mjs <folder>');
    return 2;
  }
  const { windows } = JSON.parse(readFileSync(join(folder, 'windows.json'), 'utf8'));
  if (!Array.isArray(windows) || windows.length === 0) {
    console.error(`${folder}: no window to play`);
    return 1;
  }
  let failed = 0;
  for (const window of windows) {
    const wrong = checkWindow(new Uint8Array(readFileSync(join(folder, window.file))), window.tracks);
    if (wrong.length === 0) {
      console.log(`ok ${window.window}`);
    } else {
      failed += 1;
      console.log(`FAILED ${window.window} (${window.file}):\n  ${wrong.join('\n  ')}`);
    }
  }
  console.log(`${windows.length - failed}/${windows.length} windows played as ffprobe reads them`);
  return failed === 0 ? 0 : 1;
}

process.exitCode = main(process.argv[2]);
