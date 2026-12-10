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
// from its picture by a server-side mistake would. Faulty readers stand in for
// the player's to show that the check sees them, and synthetic streams cover
// the forms of the dates the server's ffmpeg may write and the edges of each
// bound. The entries of `windows.json` are those of `fixtures/server-windows.json`,
// which the server's test writes the same (`the_manifest_has_the_keys_the_overlay_check_reads`
// in `window_form_ffmpeg.rs`): bounds the script cannot read fail instead of
// going unchecked.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { checkWindow, chromiumEdit, fileEdit, played, readEntry, topBoxes, trackSpans } from '../check-server-windows.mjs';
import { childBoxes, findChild, readUint32, sourceBufferType } from '../../web/app/core/mp4-init.js';
import { appendedStream } from '../../web/app/core/mp4-timeline.js';
import { SOUND_LATE_WINDOW } from './helpers/fake-media-source.mjs';

const SCRIPT = fileURLToPath(new URL('../check-server-windows.mjs', import.meta.url));
const FIXTURE = new URL('./fixtures/server-windows.json', import.meta.url);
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
  // A bound holds a nanosecond around itself, for the rounding of the dates.
  assert.equal(spans.vide.start, 0);
  for (const bound of [1e-9, -1e-9]) {
    assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, { vide: { start: [bound, bound] } }), [], `${bound}`);
  }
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
  const answers = [
    { plain: true },
    // Not a string, even if it reads as one.
    { toString: () => TYPE },
    'video/mp4; codecs="avc1.64000a"',
    `x${TYPE}`,
    `${TYPE}x`,
  ];
  for (const answer of answers) {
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
    // What the player is given: the header as it grows, then each chunk.
    const asked = [];
    const chunks = [];
    const recording = {
      sourceBufferType: (type, head) => {
        asked.push([type, head.length]);
        return sourceBufferType(type, head);
      },
      appendedStream: (head) => {
        const inner = appendedStream(head);
        return {
          first: inner.first,
          next: (chunk) => {
            chunks.push(chunk.length);
            return inner.next(chunk);
          },
        };
      },
    };
    assert.deepEqual(played(SOUND_LATE_WINDOW, firstRead, recording), whole, `first read of ${firstRead} bytes`);
    const heads = firstRead < MOOV_END ? [firstRead, firstRead + 1009] : [firstRead];
    assert.deepEqual(asked, heads.map((length) => ['video/mp4', length]));
    const rest = SOUND_LATE_WINDOW.length - heads.at(-1);
    assert.deepEqual(chunks, Array.from({ length: Math.ceil(rest / 1009) }, (_, index) => Math.min(1009, rest - index * 1009)));
  }
  // The checks before and after the header ask for the type of an MP4.
  const types = new Set();
  const asking = { sourceBufferType: (type, head) => (types.add(type), sourceBufferType(type, head)), appendedStream };
  assert.deepEqual(checkWindow(SOUND_LATE_WINDOW, null, asking), []);
  assert.deepEqual([...types], ['video/mp4']);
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
// `list`: its edit list, or none.
const trak = (tkhdVersion, id, list, mdhdVersion, scale, handler) =>
  box('trak', dated('tkhd', tkhdVersion, id), ...(list ? [box('edts', list)] : []), box('mdia', dated('mdhd', mdhdVersion, scale), hdlr(handler)));
const trex = (id, duration) => fullBox('trex', 0, 0, int(id), int(1), int(duration), int(0), int(0));
// `samples`: the fields each sample has, in order.
const trun = (version, flags, samples) =>
  fullBox('trun', version, flags, int(samples.length), ...(flags & 0x1 ? [int(0)] : []), ...(flags & 0x4 ? [int(0)] : []), ...samples.flat().map((field) => int(field)));
const tfdt = (version, time) => fullBox('tfdt', version, 0, int(time, version === 1 ? 8 : 4));
const ftyp = () => box('ftyp', new TextEncoder().encode('isom'), int(0));

// A picture 500 ms late in a 64-bit edit list, at 12800 units a second, then
// a sound at 48 kHz after its priming. The picture has two samples whose signed
// composition offsets put the second one first, then two more, their durations
// in their samples, the last one shown last by an unsigned offset. The sound
// has its durations in its samples, then from its fragment's defaults, after
// the optional fields of the fragment. A track fragment outside a `moof` is no
// media.
const SYNTHETIC = concat([
  ftyp(),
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
  box('free', box('traf', fullBox('tfhd', 0, 0, int(2)), tfdt(0, 0), trun(0, 0, [[]]))),
  box(
    'moof',
    box('traf', fullBox('tfhd', 0, 0, int(1)), tfdt(0, 2048), trun(0, 0x100 | 0x800, [[1024, 0], [512, 0xfffffe00]])),
    box('traf', fullBox('tfhd', 0, 0x1 | 0x2 | 0x8, int(2), int(0, 8), int(1), int(2048)), tfdt(0, 100000), trun(0, 0, [[], []])),
  ),
]);

test('each track spans its samples, from its edit list as the file or Chromium reads it', () => {
  const spans = trackSpans(SYNTHETIC, fileEdit);
  // The second picture first: 512 - 512 + 6400 - 1024 units. The last one
  // after 2048 + 1024, its offset unsigned in a version 0 run: it ends at
  // 3072 + 4294966784 + 6400 - 1024 + 512.
  assert.deepEqual(spans.vide, { start: 5376 / 12800, end: 4294975744 / 12800 });
  // From 96000 - 1024 to the end of the last fragment: two samples of 2048
  // from 100000 - 1024.
  assert.deepEqual(spans.soun, { start: 94976 / 48000, end: 103072 / 48000 });
  assert.throws(() => trackSpans(SYNTHETIC, chromiumEdit), /^Error: a track keeps an edit list of 2 edits, media times -1, 1024$/);
});

// Two tracks at 1000 units a second, each one sample of 2 s that starts at its
// `times` entry (picture, sound), after an edit list of one edit from its
// `mediaTimes` entry, or none: a stream whose dates each test sets.
function stream({ times = [0, 0], mediaTimes = [0, 0], handlers = ['vide', 'soun'], edited = true } = {}) {
  const ids = handlers.map((_, index) => index + 1);
  return concat([
    ftyp(),
    box(
      'moov',
      dated('mvhd', 0, 1000),
      ...ids.map((id, index) => trak(0, id, edited && elst(0, [[0, mediaTimes[index]]]), 0, 1000, handlers[index])),
      box('mvex', ...ids.map((id) => trex(id, 2000))),
    ),
    box('moof', ...ids.map((id, index) => box('traf', fullBox('tfhd', 0, 0, int(id)), tfdt(0, times[index]), trun(0, 0, [[]])))),
  ]);
}

// Readers that take any whole header as a picture and a sound, and append
// what `aligned` makes of it.
function accepting(bytes, aligned = (head) => head) {
  const moovEnd = topBoxes(bytes).find((found) => found.type === 'moov').end;
  return {
    sourceBufferType: (type, head) => (head.length >= moovEnd ? TYPE : null),
    appendedStream: (head) => {
      const first = aligned(head);
      return { first, next: (chunk) => (first === head ? chunk : new Uint8Array(0)) };
    },
  };
}

const readsOf = (bytes) => {
  const moovEnd = topBoxes(bytes).find((found) => found.type === 'moov').end;
  return [moovEnd - 1, moovEnd + 7, bytes.length];
};

test('a track is where its edit list places it within a millisecond, not two', () => {
  const file = stream();
  const off = (units) => checkWindow(file, null, accepting(file, () => stream({ mediaTimes: [units, 0] })));
  assert.deepEqual(off(1), []);
  assert.deepEqual(
    off(2),
    readsOf(file).flatMap((read) => [
      `first read of ${read} bytes: \`vide\` start -0.0020 s, where its edit list places it 0.0000 s`,
      `first read of ${read} bytes: \`vide\` end 1.9980 s, where its edit list places it 2.0000 s`,
    ]),
  );
});

test('the sound is held to how long after the picture it starts, not before', () => {
  const file = stream({ times: [500, 0] });
  assert.deepEqual(checkWindow(file, { gap: [-0.5, -0.5] }, accepting(file)), []);
  assert.deepEqual(
    checkWindow(file, { gap: [0.5, 0.5] }, accepting(file)),
    readsOf(file).map((read) => `first read of ${read} bytes: the sound starts -0.5000 s after the picture, not within 0.5000..0.5000 s`),
  );
});

test('a track that the window or the player lacks is reported', () => {
  const lacking = (read) => `first read of ${read} bytes: no \`soun\` track`;
  const file = stream();
  const dropping = accepting(file, () => stream({ handlers: ['vide'] }));
  assert.deepEqual(checkWindow(file, null, dropping), readsOf(file).map(lacking));
  const picture = stream({ handlers: ['vide'] });
  assert.deepEqual(checkWindow(picture, null, accepting(picture)), readsOf(picture).map(lacking));
});

test('a track without an edit list has none', () => {
  const lists = [];
  const spans = trackSpans(stream({ edited: false, times: [40, 0] }), (entries, movieScale, trackScale) => {
    lists.push(entries);
    return fileEdit(entries, movieScale, trackScale);
  });
  assert.deepEqual(lists, [[], []]);
  assert.deepEqual(spans, { vide: { start: 0.04, end: 2.04 }, soun: { start: 0, end: 2 } });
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
  assert.throws(() => chromiumEdit([edit(0, 0), edit(0, 1024)]), /edit list of 2 edits, media times 0, 1024$/);
});

test('the boxes of a stream are read with a 32 or 64-bit size, and must fit', () => {
  const wide = concat([int(1), new TextEncoder().encode('mdat'), int(24, 8), new Uint8Array(8)]);
  const bytes = concat([box('ftyp', int(0)), wide, box('free')]);
  assert.deepEqual(topBoxes(bytes), [
    { type: 'ftyp', body: 8, end: 12 },
    { type: 'mdat', body: 28, end: 36 },
    // A box may be empty.
    { type: 'free', body: 44, end: 44 },
  ]);
  assert.throws(() => topBoxes(bytes.subarray(0, 35)), /^Error: the box at byte 12 does not fit \(size 24\)$/);
  assert.throws(() => topBoxes(new Uint8Array(8)), /the box at byte 0 does not fit \(size 0\)$/);
  assert.throws(() => topBoxes(concat([int(1), new TextEncoder().encode('mdat'), int(8, 8)])), /size 8\)$/);
});

test('the entries the server writes are read, and bounds left out, renamed or malformed fail', () => {
  const [dated, undated] = JSON.parse(readFileSync(FIXTURE, 'utf8')).windows;
  assert.deepEqual(readEntry(dated), { file: 'window.mp4', name: 'dated', expected: dated.expected });
  assert.deepEqual(readEntry(undated), { file: 'window.mp4', name: 'undated', undated: 'a reason' });

  const { expected } = dated;
  const wrong = (entry) => readEntry(entry).wrong;
  const renamed = { video: expected.vide, sound: expected.soun, gaps: expected.gap };
  assert.equal(wrong({ ...dated, expected: renamed }), 'expected is { gaps, sound, video }, not { gap, soun, vide }');
  assert.equal(wrong({ ...dated, expected: { ...expected, extra: [0, 1] } }), 'expected is { extra, gap, soun, vide }, not { gap, soun, vide }');
  assert.equal(wrong({ ...dated, expected: null }), 'expected is null, not { gap, soun, vide }');
  assert.equal(wrong({ ...dated, expected: 'bounds' }), 'expected is "bounds", not { gap, soun, vide }');
  assert.equal(wrong({ ...dated, expected: 1 }), 'expected is 1, not { gap, soun, vide }');
  assert.equal(wrong({ ...dated, expected: { ...expected, soun: { begin: [0, 1], end: [0, 1] } } }), 'expected.soun is { begin, end }, not { end, start }');
  assert.equal(wrong({ ...dated, expected: { ...expected, vide: [0, 1] } }), 'expected.vide is [0,1], not { end, start }');
  const pair = (value) => wrong({ ...dated, expected: { ...expected, vide: { ...expected.vide, end: value } } });
  assert.equal(pair(1), 'expected.vide.end is 1, not [low, high]');
  for (const value of [[1, 0], [0], [0, 1, 2], ['0', 1], [0, Infinity], [Number.NaN, 1], null]) {
    assert.match(pair(value), /^expected\.vide\.end is .+, not \[low, high\]$/, JSON.stringify(value));
  }
  assert.equal(readEntry({ ...dated, expected: { ...expected, vide: { ...expected.vide, end: [1, 1] } } }).wrong, undefined);
  assert.equal(wrong({ ...dated, expected: { ...expected, gap: [1, 0] } }), 'expected.gap is [1,0], not [low, high]');

  const { file, window } = dated;
  assert.equal(wrong({ file, window }), '{ file, window }, not { expected, file, window } or { file, undated, window }');
  assert.equal(wrong({ ...dated, undated: 'a reason' }), '{ expected, file, undated, window }, not { expected, file, window } or { file, undated, window }');
  assert.equal(wrong({ file, window, bounds: expected }), '{ bounds, file, window }, not { expected, file, window } or { file, undated, window }');
  assert.equal(wrong(null), 'null, not { expected, file, window } or { file, undated, window }');
  assert.equal(wrong([]), '[], not { expected, file, window } or { file, undated, window }');
  for (const reason of ['', ' ', null, 1]) {
    assert.equal(wrong({ ...undated, undated: reason }), `undated ${JSON.stringify(reason)}, not why its dates are not checked`);
  }
  assert.equal(wrong({ ...undated, file: 1 }), 'file 1 and window "undated", not two names');
  assert.equal(wrong({ ...undated, window: null }), 'file "window.mp4" and window null, not two names');
});

test('the script checks a folder of windows and counts those placed, and those within their bounds', () => {
  const folder = mkdtempSync(join(tmpdir(), 'server-windows-'));
  try {
    writeFileSync(join(folder, 'window.mp4'), SOUND_LATE_WINDOW);
    writeFileSync(join(folder, 'early.mp4'), shorterEdit(SOUND_LATE_WINDOW, EARLIER_SEC));
    const ftyp = topBoxes(SOUND_LATE_WINDOW).find((box) => box.type === 'ftyp');
    writeFileSync(join(folder, 'broken.mp4'), SOUND_LATE_WINDOW.subarray(0, ftyp.end));
    const manifest = (windows) => writeFileSync(join(folder, 'windows.json'), JSON.stringify({ windows }));
    const fixture = JSON.parse(readFileSync(FIXTURE, 'utf8'));
    const [dated, undated] = fixture.windows;
    const run = (...args) => {
      const ran = spawnSync(process.execPath, [SCRIPT, ...args], { encoding: 'utf8' });
      return { code: ran.status, out: ran.stdout, err: ran.stderr };
    };
    const summary = (placed, within, notDated, unreadable) =>
      `placed: ${placed} windows where their edit lists place them; dated: ${within} also within the bounds of their source; ` +
      `not dated: ${notDated}; unreadable bounds: ${unreadable}\n`;

    // The windows as the server's test writes them.
    writeFileSync(join(folder, 'windows.json'), JSON.stringify(fixture));
    const passed = run(folder);
    assert.deepEqual(
      [passed.code, passed.out],
      [0, `ok dated\nok undated (dates not checked: a reason)\n${summary('2/2', '1/1', 1, 0)}`],
    );

    // Out of its bounds, or not placed at all: each counted as it is.
    const early = { ...dated, file: 'early.mp4', window: 'early' };
    const broken = { ...dated, file: 'broken.mp4', window: 'broken' };
    manifest([dated, early, broken, undated]);
    const failed = run(folder);
    assert.equal(failed.code, 1);
    assert.match(
      failed.out,
      /^ok dated\nFAILED early \(early\.mp4\):\n {2}first read of \d+ bytes: `soun` start 0\.8436 s, not within 0\.8900\.\.0\.9100 s\n {2}first read of \d+ bytes: the sound starts 0\.8436 s/,
    );
    assert.ok(failed.out.includes('\nFAILED broken (broken.mp4):\n  no `moov`\nok undated'), failed.out);
    assert.ok(failed.out.endsWith(`\n${summary('3/4', '1/3', 1, 0)}`), failed.out);

    // Out of its bounds only: placed, and still failed.
    manifest([dated, early]);
    const outside = run(folder);
    assert.equal(outside.code, 1);
    assert.ok(outside.out.endsWith(`\n${summary('2/2', '1/2', 0, 0)}`), outside.out);

    // Bounds the script cannot read fail, and are not taken for no bounds.
    const renamed = { ...dated, expected: { video: dated.expected.vide, sound: dated.expected.soun, gaps: dated.expected.gap } };
    manifest([renamed, undated]);
    const unreadable = run(folder);
    assert.deepEqual(
      [unreadable.code, unreadable.out],
      [
        1,
        'FAILED window 0: expected is { gaps, sound, video }, not { gap, soun, vide }\n' +
          `ok undated (dates not checked: a reason)\n${summary('1/2', '0/0', 1, 1)}`,
      ],
    );

    manifest([]);
    const empty = run(folder);
    assert.equal(empty.code, 1);
    assert.ok(empty.err.includes(`${folder}: no window to play\n`), empty.err);

    const usage = run();
    assert.equal(usage.code, 2);
    assert.ok(usage.err.includes('usage: node apps/lc-overlay/dev/check-server-windows.mjs <folder>\n'), usage.err);
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
});
