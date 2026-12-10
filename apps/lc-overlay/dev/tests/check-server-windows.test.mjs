// The check that plays the server's windows through the overlay's readers
// (`apps/lc-overlay/dev/check-server-windows.mjs`, run by the `media-ffmpeg`
// workflow on the windows of the server's own pipeline) reports a window that
// plays out of place, or readers that misplay one, and passes a window that
// plays where it should. Without these tests, a check that reports nothing
// would pass every window.
//
// The window is the sound-late fixture of `mp4-timeline.test.mjs` (a real
// ffmpeg window, its sound after an empty edit; ffprobe starts the sound at
// 0.903560 s and the picture at 0). The misplaced one is the same window with
// that empty edit 60 ms shorter: its sound plays 60 ms early, as a sound moved
// from its picture by a server-side mistake would. Synthetic boxes cover the
// forms of the dates the server's ffmpeg may write.

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { checkWindow, chromiumEdit, fileEdit, main, played, topBoxes, trackSpans } from '../check-server-windows.mjs';
import { childBoxes, findChild, readUint32, sourceBufferType } from '../../web/app/core/mp4-init.js';
import { appendedStream } from '../../web/app/core/mp4-timeline.js';
import { SOUND_LATE_WINDOW } from './helpers/fake-media-source.mjs';

const SCRIPT = fileURLToPath(new URL('../check-server-windows.mjs', import.meta.url));
const SOUND_START_SEC = 0.90356;
const EARLIER_SEC = 0.06;
const TYPE = 'video/mp4; codecs="avc1.64000a,mp4a.40.2"';
const handlerOf = (bytes, trak) => {
  const hdlr = findChild(bytes, findChild(bytes, trak, 'mdia'), 'hdlr');
  return new TextDecoder('latin1').decode(bytes.subarray(hdlr.body + 8, hdlr.body + 12));
};
const moovOf = (bytes) => childBoxes(bytes, 0, bytes.length).boxes.find((box) => box.type === 'moov');
const MOOV_END = moovOf(SOUND_LATE_WINDOW).end;

function concat(parts) {
  const joined = new Uint8Array(parts.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    joined.set(part, offset);
    offset += part.length;
  }
  return joined;
}

// `bytes` with the first entry of the edit list of its sound changed by
// `change(view, entry, movieScale)`, `entry` the offset of that entry.
function withSoundEdit(bytes, change) {
  const copy = bytes.slice();
  const moov = moovOf(copy);
  const trak = childBoxes(copy, moov.body, moov.end).boxes.find((box) => box.type === 'trak' && handlerOf(copy, box) === 'soun');
  const elst = findChild(copy, findChild(copy, trak, 'edts'), 'elst');
  assert.equal(copy[elst.body], 0, 'a 32-bit edit list');
  const mvhd = findChild(copy, moov, 'mvhd');
  const movieScale = readUint32(copy, mvhd.body + (copy[mvhd.body] === 1 ? 20 : 12));
  change(new DataView(copy.buffer), elst.body + 8, movieScale);
  return copy;
}

// The empty edit before the sound `seconds` shorter.
const shorterEdit = (bytes, seconds) =>
  withSoundEdit(bytes, (view, entry, movieScale) => {
    assert.equal(view.getInt32(entry + 4), -1, 'the first edit is empty');
    view.setUint32(entry, view.getUint32(entry) - Math.round(seconds * movieScale));
  });

// Where the tracks of the window may be, as the server side bounds them.
const bounds = (sound) => ({
  vide: { start: [-0.002, 0.002], end: [0, 10] },
  soun: { start: [sound - 0.002, sound + 0.002], end: [0, 10] },
  gap: [sound - 0.004, sound + 0.004],
});

test('a window that plays where its source has its tracks passes', () => {
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, bounds(SOUND_START_SEC)), []);
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, null), []);
});

test('a window whose sound plays early is reported', () => {
  const early = shorterEdit(SOUND_LATE_WINDOW, EARLIER_SEC);

  const wrong = checkWindow(early, bounds(SOUND_START_SEC));

  const reads = [MOOV_END - 1, MOOV_END + 7, early.length];
  assert.deepEqual(
    wrong,
    reads.flatMap((read) => [
      `first read of ${read} bytes: \`soun\` start 0.8436 s, not within 0.9016..0.9056 s`,
      `first read of ${read} bytes: the sound starts 0.8436 s after the picture, not within 0.8996..0.9076 s`,
    ]),
  );
  // Its own edit list places it there: only its source tells it is early.
  assert.deepEqual(checkWindow(early, null), []);
});

test('each edge and the gap are held to their bounds, edges included', () => {
  const spans = trackSpans(SOUND_LATE_WINDOW, fileEdit);
  const exact = {
    vide: { start: [spans.vide.start, spans.vide.start], end: [spans.vide.end, spans.vide.end] },
    soun: { start: [spans.soun.start, spans.soun.start], end: [spans.soun.end, spans.soun.end] },
    gap: [spans.soun.start - spans.vide.start, spans.soun.start - spans.vide.start],
  };
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, exact), []);
  const moved = (handler, edge, by) => ({
    ...exact,
    [handler]: { ...exact[handler], [edge]: exact[handler][edge].map((value) => value + by) },
  });
  const firstLine = (expected) => checkWindow(SOUND_LATE_WINDOW, expected)[0];
  assert.match(firstLine(moved('vide', 'start', 0.001)), /: `vide` start 0\.0000 s, not within 0\.0010\.\.0\.0010 s$/);
  assert.match(firstLine(moved('vide', 'end', -0.001)), /: `vide` end \d\.\d{4} s, not within /);
  assert.match(firstLine(moved('soun', 'end', 0.001)), /: `soun` end \d\.\d{4} s, not within /);
  assert.match(firstLine({ ...exact, gap: exact.gap.map((value) => value - 0.001) }), /: the sound starts 0\.9036 s after the picture, not within 0\.9026\.\.0\.9026 s$/);
  // Bounds left out are not checked.
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, { gap: exact.gap }), []);
});

test('readers that answer before the whole header, or not a picture and a sound, are reported', () => {
  const early = {
    sourceBufferType: (type, head) => (head.length >= 8 ? TYPE : sourceBufferType(type, head)),
    appendedStream,
  };
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, null, early).slice(0, 2), [
    `8 bytes: ${JSON.stringify(TYPE)} before the whole header`,
    `${MOOV_END - 1} bytes: ${JSON.stringify(TYPE)} before the whole header`,
  ]);
  for (const answer of [{ plain: true }, 'video/mp4; codecs="avc1.64000a"']) {
    const wrong = { sourceBufferType: (type, head) => (sourceBufferType(type, head) === null ? null : answer), appendedStream };
    const lines = checkWindow(SOUND_LATE_WINDOW, null, wrong).filter((line) => line.includes('not a picture and a sound'));
    // Reported once, at the first length it reads: the whole window.
    assert.deepEqual(lines, [`${SOUND_LATE_WINDOW.length} bytes: ${JSON.stringify(answer)}, not a picture and a sound`]);
  }
  // Each length after the header counts, one chunk after it included.
  const once = {
    sourceBufferType: (type, head) => (head.length === MOOV_END + 1009 ? null : sourceBufferType(type, head)),
    appendedStream,
  };
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, null, once), [`${MOOV_END + 1009} bytes: null, not a picture and a sound`]);
});

test('an aligner that misplaces a track, or leaves its empty edit, is reported', () => {
  const misplacing = { sourceBufferType, appendedStream: (head) => appendedStream(shorterEdit(head, EARLIER_SEC)) };
  const wrong = checkWindow(SOUND_LATE_WINDOW, null, misplacing);
  const end = trackSpans(SOUND_LATE_WINDOW, fileEdit).soun.end;
  assert.deepEqual(
    wrong,
    [MOOV_END - 1, MOOV_END + 7, SOUND_LATE_WINDOW.length].flatMap((read) => [
      `first read of ${read} bytes: \`soun\` start 0.8436 s, where its edit list places it 0.9036 s`,
      `first read of ${read} bytes: \`soun\` end ${(end - EARLIER_SEC).toFixed(4)} s, where its edit list places it ${end.toFixed(4)} s`,
    ]),
  );

  const unaligned = { sourceBufferType, appendedStream: (head) => ({ first: head, next: (chunk) => chunk }) };
  assert.deepEqual(
    checkWindow(SOUND_LATE_WINDOW, null, unaligned),
    [MOOV_END - 1, MOOV_END + 7, SOUND_LATE_WINDOW.length].map(
      (read) => `first read of ${read} bytes: a track keeps an edit list of 2 edits, media times -1, 0`,
    ),
  );
});

test('a window whose edit list cannot be played in time is reported', () => {
  // Two edits of media: Chromium would play the sound out of time.
  const doubled = withSoundEdit(SOUND_LATE_WINDOW, (view, entry) => view.setInt32(entry + 4, 0));
  assert.deepEqual(checkWindow(doubled, null), ['an edit list of 2 edits']);
  const ftyp = childBoxes(SOUND_LATE_WINDOW, 0, SOUND_LATE_WINDOW.length).boxes[0];
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW.subarray(0, ftyp.end), null), ['no `moov`']);
});

test('the stream is appended as the player appends it, however it is read', () => {
  const head = SOUND_LATE_WINDOW.subarray(0, MOOV_END + 7);
  const stream = appendedStream(head);
  const whole = concat([stream.first, stream.next(SOUND_LATE_WINDOW.subarray(MOOV_END + 7))]);
  for (const firstRead of [MOOV_END - 1, MOOV_END + 7, SOUND_LATE_WINDOW.length]) {
    assert.deepEqual(played(SOUND_LATE_WINDOW, firstRead), whole, `first read of ${firstRead} bytes`);
  }
  assert.throws(() => played(SOUND_LATE_WINDOW.subarray(0, MOOV_END - 1), MOOV_END - 1), /the header never became whole/);
});

// Synthetic boxes, for the forms of dates ffmpeg may write.

function box(type, ...parts) {
  const body = concat(parts);
  const bytes = new Uint8Array(8 + body.length);
  new DataView(bytes.buffer).setUint32(0, bytes.length);
  bytes.set(new TextEncoder().encode(type), 4);
  bytes.set(body, 8);
  return bytes;
}

function int(value, size = 4) {
  const bytes = new Uint8Array(size);
  const view = new DataView(bytes.buffer);
  if (size === 8) {
    view.setBigInt64(0, BigInt(value));
  } else {
    view.setInt32(0, value);
  }
  return bytes;
}

const fullBox = (type, version, flags, ...parts) => box(type, int((version << 24) | flags), ...parts);
// A header box of version 0 or 1: dates, then `value` (a timescale or a track).
const dated = (type, version, value) => fullBox(type, version, 0, int(0, version === 1 ? 16 : 8), int(value), new Uint8Array(8));
const hdlr = (handler) => fullBox('hdlr', 0, 0, int(0), new TextEncoder().encode(handler), new Uint8Array(12));
const elst = (version, entries) =>
  fullBox('elst', version, 0, int(entries.length), ...entries.flatMap(([duration, time]) => [int(duration, version === 1 ? 8 : 4), int(time, version === 1 ? 8 : 4), int(0x10000)]));
const trak = (tkhdVersion, id, list, mdhdVersion, scale, handler) =>
  box('trak', dated('tkhd', tkhdVersion, id), box('edts', list), box('mdia', dated('mdhd', mdhdVersion, scale), hdlr(handler)));
const trex = (id, duration) => fullBox('trex', 0, 0, int(id), int(1), int(duration), int(0), int(0));
// `samples`: the fields each sample has, in order.
const trun = (version, flags, samples) =>
  fullBox('trun', version, flags, int(samples.length), ...(flags & 0x1 ? [int(0)] : []), ...(flags & 0x4 ? [int(0)] : []), ...samples.flat().map((field) => int(field)));
const tfdt = (version, time) => fullBox('tfdt', version, 0, int(time, version === 1 ? 8 : 4));

// A picture 500 ms late in a 64-bit edit list, at 12800 units a second, two
// samples whose signed composition offsets put the second one first; a sound at
// 48 kHz after its priming, its durations in its samples, then in its fragment.
const SYNTHETIC = concat([
  box('ftyp', new TextEncoder().encode('isom'), int(0)),
  box(
    'moov',
    dated('mvhd', 0, 1000),
    trak(0, 1, elst(1, [[500, -1], [0, 1024]]), 1, 12800, 'vide'),
    trak(1, 2, elst(0, [[0, 1024]]), 0, 48000, 'soun'),
    box('mvex', trex(1, 512), trex(2, 1024)),
  ),
  box(
    'moof',
    box('traf', fullBox('tfhd', 0, 0, int(1)), tfdt(1, 0), trun(1, 0x1 | 0x4 | 0x800, [[1024], [-512]])),
    box('traf', fullBox('tfhd', 0, 0x1 | 0x2 | 0x8, int(2), int(0, 8), int(1), int(2048)), tfdt(0, 96000), trun(0, 0x100 | 0x200 | 0x400, [[1024, 9, 0], [512, 9, 0]])),
  ),
  box('moof', box('traf', fullBox('tfhd', 0, 0x8, int(2), int(2048)), tfdt(0, 100000), trun(0, 0, [[]]))),
]);

test('each track spans its samples, from its edit list as the file or Chromium reads it', () => {
  const spans = trackSpans(SYNTHETIC, fileEdit);
  // The second picture first: 512 - 512 + 6400 - 1024 units; the first ends at
  // 1024 + 6400 - 1024 + 512.
  assert.deepEqual(spans.vide, { start: 5376 / 12800, end: 6912 / 12800 });
  // From 96000 - 1024 to the end of the last fragment: 100000 - 1024 + 2048.
  assert.deepEqual(spans.soun, { start: 94976 / 48000, end: 101024 / 48000 });
  assert.throws(() => trackSpans(SYNTHETIC, chromiumEdit), /^Error: a track keeps an edit list of 2 edits, media times -1, 1024$/);
});

test('an edit list is read as the file says, or as Chromium plays it', () => {
  const edit = (duration, mediaTime) => ({ duration, mediaTime });
  assert.deepEqual(fileEdit([], 1000, 48000), { delay: 0, mediaTime: 0 });
  assert.deepEqual(fileEdit([edit(250, -1), edit(250, -1), edit(0, 1024)], 1000, 48000), { delay: 24000, mediaTime: 1024 });
  assert.deepEqual(fileEdit([edit(500, -1)], 1000, 30), { delay: 15, mediaTime: 0 });
  assert.throws(() => fileEdit([edit(0, 0), edit(0, 1024)], 1000, 48000), /^Error: an edit list of 2 edits$/);
  assert.throws(() => fileEdit([edit(0, -2)], 1000, 48000), /^Error: an edit list of 1 edits$/);
  assert.deepEqual(chromiumEdit([]), { delay: 0, mediaTime: 0 });
  assert.deepEqual(chromiumEdit([edit(0, 1024)]), { delay: 0, mediaTime: 1024 });
  assert.throws(() => chromiumEdit([edit(500, -1)]), /edit list of 1 edits, media times -1$/);
});

test('the boxes of a stream are read with a 32 or 64-bit size, and must fit', () => {
  const wide = concat([int(1), new TextEncoder().encode('mdat'), int(24, 8), new Uint8Array(8)]);
  const stream = concat([box('ftyp', int(0)), wide]);
  assert.deepEqual(topBoxes(stream), [
    { type: 'ftyp', body: 8, end: 12 },
    { type: 'mdat', body: 28, end: 36 },
  ]);
  assert.throws(() => topBoxes(stream.subarray(0, 35)), /^Error: the box at byte 12 does not fit \(size 24\)$/);
  assert.throws(() => topBoxes(new Uint8Array(8)), /the box at byte 0 does not fit \(size 0\)$/);
  assert.throws(() => topBoxes(concat([int(1), new TextEncoder().encode('mdat'), int(8, 8)])), /size 8\)$/);
});

test('the script checks a folder of windows and says how many passed', () => {
  const folder = mkdtempSync(join(tmpdir(), 'server-windows-'));
  try {
    writeFileSync(join(folder, 'good.mp4'), SOUND_LATE_WINDOW);
    writeFileSync(join(folder, 'early.mp4'), shorterEdit(SOUND_LATE_WINDOW, EARLIER_SEC));
    const manifest = (windows) => writeFileSync(join(folder, 'windows.json'), JSON.stringify({ windows }));
    const good = { file: 'good.mp4', window: 'good', expected: bounds(SOUND_START_SEC) };
    const run = () => {
      try {
        return { code: 0, out: execFileSync(process.execPath, [SCRIPT, folder], { encoding: 'utf8' }) };
      } catch (error) {
        return { code: error.status, out: error.stdout };
      }
    };

    manifest([good, { file: 'good.mp4', window: 'undated', expected: null }]);
    assert.deepEqual(run(), {
      code: 0,
      out: 'ok good\nok undated (dates not checked)\n2/2 windows played where their edit lists place them, 1 of them within the bounds of their source\n',
    });

    manifest([good, { file: 'early.mp4', window: 'early', expected: bounds(SOUND_START_SEC) }]);
    const failed = run();
    assert.equal(failed.code, 1);
    assert.match(failed.out, /^FAILED early \(early\.mp4\):\n {2}first read of \d+ bytes: `soun` start 0\.8436 s/m);
    assert.match(failed.out, /\n1\/2 windows played where their edit lists place them, 2 of them within the bounds of their source\n$/);

    manifest([]);
    assert.equal(run().code, 1);
    assert.equal(main(undefined), 2);
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
});
