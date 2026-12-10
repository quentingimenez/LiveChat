// A progressive window whose track starts late plays it where it starts.
//
// The server writes each window with ffmpeg's `delay_moov`: a track that starts
// after the other gets an empty edit (`elst` entry of media time -1) until it
// starts. Chromium's Media Source Extensions ignore an edit list of more than
// one entry, so such a track played early, out of time with the other (a sound
// 0.9 s early, a picture 0.43 s early). These tests protect that:
// - read as Chromium reads them, the aligned windows start each track where
//   ffprobe (which reads edit lists as ffmpeg writes them) starts it;
// - the result does not depend on how the stream is cut into chunks;
// - a window whose tracks start on time, or an edit list of another form, is
//   left as it is.
//
// The fixtures are whole windows written with the server's flags, from a
// 3 s source with a flash and a beep on every second (96x54, 30 fps, GOP 15
// with B-frames, AAC mono 44.1 kHz; ffmpeg 9.0.2):
//   ffmpeg -f lavfi -i color=c=black:s=96x54:r=30:d=3 -f lavfi -i sine=f=1000:r=44100:d=3
//     -filter_complex "[0:v]geq=lum='if(lt(mod(T,1),0.03),235,16)':cb=128:cr=128[v];
//                      [1:a]volume='if(lt(mod(t,1),0.05),1,0)':eval=frame[a]"
//     -map [v] -map [a] -c:v libx264 -g 15 -bf 2 -pix_fmt yuv420p -c:a aac -ac 1 -b:a 32k sync.mp4
//   sound late: -c:v copy -af atrim=start=0.95; picture late: -vf trim=start=0.5 (re-encoded)
//   window: -map 0:v:0 -map 0:a:0? -c:v copy -c:a aac -b:a 32k
//     -movflags frag_keyframe+empty_moov+delay_moov+default_base_moof -frag_duration 500000 -f mp4 pipe:1
//   seek window: -ss 0.34 before -i, -c:v libx264 -preset ultrafast -pix_fmt yuv420p
// ffprobe start times: sound-late 0.903560 s (sound), picture-late 0.5 s
// (picture), seek-window 0.033333 s (picture, entered between two frames).

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { alignLateTracks, appendedStream } from '../../web/app/core/mp4-timeline.js';
import {
  PICTURE_LATE_WINDOW,
  SEEK_WINDOW,
  SOUND_LATE_WINDOW,
  createFakeEnv,
  flush,
} from './helpers/fake-media-source.mjs';

const PICTURE = 1;
const SOUND = 2;

function concat(parts) {
  const bytes = parts.map((part) => (part instanceof Uint8Array ? part : new Uint8Array(part)));
  const joined = new Uint8Array(bytes.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of bytes) {
    joined.set(part, offset);
    offset += part.length;
  }
  return joined;
}

// The stream cut into `size`-byte chunks, the first holding the whole header.
function aligned(bytes, size = bytes.length, headSize = 2000) {
  const result = alignLateTracks(bytes.subarray(0, headSize));
  if (result === null) {
    return null;
  }
  const parts = [result.head];
  for (let at = headSize; at < bytes.length; at += size) {
    parts.push(result.push(bytes.subarray(at, at + size)));
  }
  return concat(parts);
}

// Where each track starts once Chromium placed the bytes (see the fake).
async function trackStarts(bytes, offsetSec = 0) {
  const fake = createFakeEnv({ parseMp4: true });
  const source = new fake.FakeMediaSource();
  source.open();
  const buffer = source.addSourceBuffer('video/mp4');
  buffer.timestampOffset = offsetSec;
  buffer.appendBuffer(bytes);
  await flush();
  return {
    picture: buffer.rangesOfTrack(PICTURE)[0][0],
    sound: buffer.rangesOfTrack(SOUND)[0][0],
  };
}

const near = (actual, expected, label) =>
  assert.ok(Math.abs(actual - expected) < 0.001, `${label}: ${actual} instead of ${expected}`);

test('a sound that starts late is placed where ffmpeg starts it', async () => {
  const before = await trackStarts(SOUND_LATE_WINDOW);
  near(before.sound, 0, 'Chromium ignores the empty edit');

  const after = await trackStarts(aligned(SOUND_LATE_WINDOW));

  near(after.sound, 0.90356, 'sound');
  near(after.picture, 0, 'the picture stays');
});

test('a picture that starts late is placed where ffmpeg starts it', async () => {
  const before = await trackStarts(PICTURE_LATE_WINDOW);
  near(before.picture, 1 / 15, 'Chromium ignores the empty edit');

  const after = await trackStarts(aligned(PICTURE_LATE_WINDOW));

  near(after.picture, 0.5, 'picture');
  near(after.sound, 0, 'the sound stays');
});

test('a window entered between two frames starts its picture at the next frame', async () => {
  const after = await trackStarts(aligned(SEEK_WINDOW), 0.34);

  near(after.picture, 0.34 + 1 / 30, 'picture');
  // The sound begins with its priming (1024 samples), cut at its edit.
  near(after.sound, 0.34 - 1024 / 44100, 'sound');
});

test('the result does not depend on how the stream is cut', () => {
  for (const window of [SOUND_LATE_WINDOW, PICTURE_LATE_WINDOW, SEEK_WINDOW]) {
    const whole = aligned(window);
    // Only the empty entry (12 bytes) leaves the header.
    assert.equal(whole.length, window.length - 12);
    for (const size of [1, 7, 512, 777]) {
      assert.deepEqual(aligned(window, size), whole, `chunks of ${size} bytes`);
    }
  }
});

test('a window whose tracks start on time is appended as it is', () => {
  const onTime = new Uint8Array(readFileSync(new URL('../fixtures/progressive-av-head.mp4', import.meta.url)));
  assert.equal(alignLateTracks(onTime), null);
  // Without a whole header, or with a header that has no timescale.
  assert.equal(alignLateTracks(SOUND_LATE_WINDOW.subarray(0, 100)), null);  // A MP3, which has no MP4 header.
  // The server streams a sound alone as an MP3 (outside the contract checked
  // by crates/lc-media/tests/window_form_ffmpeg.rs): whole or its start, it
  // is appended as it is.
  const mp3 = new Uint8Array(readFileSync(new URL('../fixtures/sample.mp3', import.meta.url)));
  assert.equal(alignLateTracks(mp3), null);
  assert.equal(alignLateTracks(mp3.subarray(0, 4096)), null);
});

// What the player appends: the same bytes as `alignLateTracks` gives, or the
// stream as it is.
test('the player appends a late window aligned, and another one as it is', () => {
  const headSize = 2000;
  const late = appendedStream(SOUND_LATE_WINDOW.subarray(0, headSize));
  const rest = late.next(SOUND_LATE_WINDOW.subarray(headSize));
  assert.deepEqual(concat([late.first, rest]), aligned(SOUND_LATE_WINDOW));

  const mp3 = new Uint8Array(readFileSync(new URL('../fixtures/sample.mp3', import.meta.url)));
  const plain = appendedStream(mp3.subarray(0, 4096));
  assert.deepEqual(plain.first, mp3.subarray(0, 4096));
  assert.deepEqual(plain.next(mp3.subarray(4096)), mp3.subarray(4096));
});

// Synthetic boxes, for the forms ffmpeg does not write.

function box(type, ...parts) {
  const body = concat(parts);
  const bytes = new Uint8Array(8 + body.length);
  new DataView(bytes.buffer).setUint32(0, bytes.length);
  bytes.set(new TextEncoder().encode(type), 4);
  bytes.set(body, 8);
  return bytes;
}

function u32(value) {
  const bytes = new Uint8Array(4);
  new DataView(bytes.buffer).setUint32(0, value >>> 0);
  return bytes;
}

function u64(value) {
  const bytes = new Uint8Array(8);
  new DataView(bytes.buffer).setBigInt64(0, BigInt(value));
  return bytes;
}

const ftyp = () => box('ftyp', new TextEncoder().encode('isom'), u32(0));
// `mvhd`, `tkhd` and `mdhd` version 0: dates, then the timescale or the track.
const mvhd = (scale) => box('mvhd', u32(0), u32(0), u32(0), u32(scale), new Uint8Array(84));
const tkhd = (id) => box('tkhd', u32(0), u32(0), u32(0), u32(id), new Uint8Array(68));
const mdhd = (scale) => box('mdhd', u32(0), u32(0), u32(0), u32(scale), u32(0), u32(0));

// `entries`: [duration, mediaTime] pairs, in a version 0 or 1 list.
function elst(entries, version = 0) {
  const fields = entries.map(([duration, mediaTime]) =>
    version === 1 ? concat([u64(duration), u64(mediaTime), u32(0x10000)]) : concat([u32(duration), u32(mediaTime), u32(0x10000)]),
  );
  return box('elst', u32(version << 24), u32(entries.length), ...fields);
}

const trak = (id, scale, list) => box('trak', tkhd(id), ...(list ? [box('edts', list)] : []), box('mdia', mdhd(scale)));
const head = (...traks) => concat([ftyp(), box('moov', mvhd(1000), ...traks)]);

function tfdt(time, version = 1) {
  return version === 1 ? box('tfdt', u32(1 << 24), u64(time)) : box('tfdt', u32(0), u32(time));
}

const traf = (id, time, version) => box('traf', box('tfhd', u32(0), u32(id)), tfdt(time, version));
const moof = (...trafs) => box('moof', ...trafs);

// The decode time of each track fragment of `bytes`, in order.
function decodeTimes(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const times = [];
  const text = new TextDecoder('latin1').decode(bytes);
  for (let at = text.indexOf('tfdt'); at !== -1; at = text.indexOf('tfdt', at + 4)) {
    times.push(bytes[at + 4] === 1 ? Number(view.getBigUint64(at + 8)) : view.getUint32(at + 8));
  }
  return times;
}

test('only a late track moves, by its empty edits, in its own units', () => {
  // Track 1 is 2.5 s late (two empty edits), track 2 on time.
  const result = alignLateTracks(
    head(trak(1, 90000, elst([[2000, -1], [500, -1], [0, 0]])), trak(2, 48000, elst([[0, 1024]]))),
  );
  assert.notEqual(result, null);

  const fragment = moof(traf(1, 9000), traf(2, 4800));
  assert.deepEqual(decodeTimes(result.push(fragment)), [9000 + 2.5 * 90000, 4800]);
  assert.deepEqual(decodeTimes(fragment), [9000, 4800], 'the bytes received are not changed');
  // The header keeps only the edit where the media starts.
  assert.deepEqual(result.head, head(trak(1, 90000, elst([[0, 0]])), trak(2, 48000, elst([[0, 1024]]))));
});

test('only the tracks, their edit lists and their fragments change', () => {
  // A box of the movie shaped as a late track is not one.
  const lookalike = box('udta', tkhd(1), box('edts', elst([[500, -1], [0, 0]])), box('mdia', mdhd(1000)));
  assert.equal(alignLateTracks(head(trak(1, 1000, elst([[0, 0]])), lookalike)), null);

  // An edit box keeps what it holds besides its list.
  const late = (list) => box('trak', tkhd(1), box('edts', list, box('free')), box('mdia', mdhd(1000)));
  const result = alignLateTracks(head(late(elst([[500, -1], [0, 0]]))));
  assert.deepEqual(result.head, head(late(elst([[0, 0]]))));

  // A box of the fragment shaped as a track fragment is not one.
  const fragment = moof(box('skip', box('tfhd', u32(0), u32(1)), tfdt(10)), traf(1, 10));
  assert.deepEqual(decodeTimes(result.push(fragment)), [10, 510]);
});

test('a 64-bit edit list and a 32-bit decode time move the same way', () => {
  const result = alignLateTracks(head(trak(3, 1000, elst([[250, -1], [0, 0]], 1))));
  assert.deepEqual(result.head, head(trak(3, 1000, elst([[0, 0]], 1))));

  assert.deepEqual(decodeTimes(result.push(moof(traf(3, 100, 0)))), [350]);
  assert.deepEqual(decodeTimes(result.push(moof(traf(3, 2 ** 40, 1)))), [2 ** 40 + 250]);
  // A 32-bit decode time takes the delay up to its last value in 32 bits.
  const last = moof(traf(3, 0xffffffff - 250, 0));
  const moved = result.push(last);
  assert.deepEqual(decodeTimes(moved), [0xffffffff]);
  assert.equal(moved.length, last.length);
});

// The `moof` of a fragment whose one sample is in the `mdat` after it:
// track 3 (delayed) finds it from the `moof` (`own`), track 4 from the start
// of the stream (`base`, then `after` from there). Its sequence number, a
// run without offset and a box that only holds something like a run stay as
// they are. With a 64-bit size when `large`.
function fragmentHead({ time, version = 0, own = 0, base = 0, after = 0, large = false }) {
  const run = (flags, ...fields) => box('trun', u32(flags), u32(1), ...fields);
  const children = [
    box('mfhd', u32(0), u32(7)),
    box('traf', box('tfhd', u32(0x020000), u32(3)), tfdt(time, version), run(1, u32(own))),
    box('skip', run(1, u32(12345))),
    box('traf', box('tfhd', u32(1), u32(4), u64(base)), tfdt(0, 1), run(1, u32(after)), run(0x100, u32(1024))),
  ];
  return large ? largeBox('moof', ...children) : box('moof', ...children);
}

// The sample track 3 points at in a fragment at the start of `bytes`.
function sampleOf(bytes, length) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const trun = new TextDecoder('latin1').decode(bytes).indexOf('trun');
  const offset = view.getInt32(trun + 12);
  return bytes.subarray(offset, offset + length);
}

test('a 32-bit decode time that the delay takes past 32 bits becomes a 64-bit one', () => {
  const result = alignLateTracks(head(trak(3, 1000, elst([[250, -1], [0, 0]]))));
  const samples = box('mdat', new Uint8Array([1, 2, 3, 4, 5]));
  const time = 0xffffffff - 100;

  for (const large of [false, true]) {
    const size = fragmentHead({ time, large }).length;
    const fragment = concat([fragmentHead({ time, own: size + 8, base: size + 8, large }), samples]);
    const received = fragment.slice();

    const moved = result.push(fragment);

    // As written with a 64-bit decode time (and an 8-byte header): the media
    // after it moves by as many bytes, and every data offset with it.
    const wider = fragmentHead({ time: time + 250, version: 1 }).length;
    const growth = wider - size;
    const expected = fragmentHead({ time: time + 250, version: 1, own: wider + 8, base: size + 8, after: growth });
    assert.deepEqual(moved, concat([expected, samples]), `large: ${large}`);
    assert.deepEqual(sampleOf(moved, 5), samples.subarray(8));
    assert.deepEqual(fragment, received, 'the bytes received stay');
  }
});

test('an empty edit followed by the priming of a sound moves it and keeps the priming', () => {
  // The likely form of a late sound in ffmpeg 5.1: its media starts after
  // the AAC priming (1024 samples).
  const result = alignLateTracks(head(trak(2, 44100, elst([[1500, -1], [3000, 1024]]))));

  assert.deepEqual(result.head, head(trak(2, 44100, elst([[3000, 1024]]))));
  assert.deepEqual(decodeTimes(result.push(moof(traf(2, 0)))), [1.5 * 44100]);
});

// `mvhd`, `tkhd` and `mdhd` version 1: 64-bit dates.
const dates64 = () => [u32(1 << 24), u64(3_000_000_000), u64(3_000_000_001)];
const mvhd64 = (scale) => box('mvhd', ...dates64(), u32(scale), new Uint8Array(96));
const tkhd64 = (id) => box('tkhd', ...dates64(), u32(id), new Uint8Array(80));
const mdhd64 = (scale) => box('mdhd', ...dates64(), u32(scale), u64(0), u32(0));

test('a header with 64-bit dates gives its timescales and track numbers', () => {
  const list = box('edts', elst([[500, -1], [0, 0]]));
  const late = box('trak', tkhd64(7), list, box('mdia', mdhd64(90000)));
  const result = alignLateTracks(concat([ftyp(), box('moov', mvhd64(1000), late)]));

  // Half a second of the movie, in the units of the track.
  assert.deepEqual(decodeTimes(result.push(moof(traf(7, 0)))), [45000]);
});

test('an edit list of another form leaves the track where it is', () => {
  const forms = [
    [[0, 0]],
    [[500, -1]],
    [[0, 0], [500, -1]],
    [[500, -1], [0, 0], [0, 0]],
    [[500, -1], [100, -2]],
    // An empty edit too short to move the track by one of its units.
    [[0, -1], [0, 0]],
  ];
  for (const entries of forms) {
    assert.equal(alignLateTracks(head(trak(1, 1000, elst(entries)))), null, JSON.stringify(entries));
  }
  // A list announcing more entries than it holds, whatever the bytes after it.
  const short = elst([[500, -1], [0, 0]]);
  new DataView(short.buffer).setUint32(12, 3);
  assert.equal(alignLateTracks(head(trak(1, 1000, short))), null);
  const cut = elst([[500, -1]]);
  new DataView(cut.buffer).setUint32(12, 2);
  // Read as an entry, the `mdia` box after it would start the media.
  assert.equal(alignLateTracks(head(trak(1, 1000, cut))), null);
  // A track without edit list, a movie without timescale.
  assert.equal(alignLateTracks(head(trak(1, 1000, null))), null);
  assert.equal(alignLateTracks(concat([ftyp(), box('moov', mvhd(0), trak(1, 1000, elst([[500, -1], [0, 0]])))])), null);
});

test('the fragments after a box of unknown size pass unchanged', () => {
  const result = alignLateTracks(head(trak(1, 1000, elst([[500, -1], [0, 0]]))));
  const fragment = moof(traf(1, 10));
  const open = concat([u32(0), new TextEncoder().encode('mdat'), fragment]);

  assert.deepEqual(decodeTimes(result.push(concat([fragment, open]))), [510, 10]);

  // A fragment header of unknown size cannot be held until whole either.
  const other = alignLateTracks(head(trak(1, 1000, elst([[500, -1], [0, 0]]))));
  const openMoof = concat([u32(0), new TextEncoder().encode('moof'), fragment]);
  assert.deepEqual(other.push(openMoof), openMoof);
});

// A box whose size is written in 64 bits (size field 1, then the size).
function largeBox(type, ...parts) {
  const body = concat(parts);
  const bytes = new Uint8Array(16 + body.length);
  const view = new DataView(bytes.buffer);
  view.setUint32(0, 1);
  bytes.set(new TextEncoder().encode(type), 4);
  view.setBigUint64(8, BigInt(bytes.length));
  bytes.set(body, 16);
  return bytes;
}

// `bytes` with every top-level `mdat` written with a 64-bit size, and their
// number.
function withLargeMdats(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const parts = [];
  let count = 0;
  for (let at = 0; at < bytes.length; at += view.getUint32(at)) {
    const size = view.getUint32(at);
    if (new TextDecoder('latin1').decode(bytes.subarray(at + 4, at + 8)) === 'mdat') {
      parts.push(largeBox('mdat', bytes.subarray(at + 8, at + size)));
      count += 1;
    } else {
      parts.push(bytes.subarray(at, at + size));
    }
  }
  return { bytes: concat(parts), count };
}

test('the fragments after a box with a 64-bit size still move', () => {
  const expected = decodeTimes(aligned(SOUND_LATE_WINDOW));
  const { bytes: crafted, count } = withLargeMdats(SOUND_LATE_WINDOW);
  assert.ok(count > 2, `${count} mdat`);
  assert.equal(crafted.length, SOUND_LATE_WINDOW.length + 8 * count);

  // Some chunks end inside a 64-bit header.
  for (const size of [crafted.length, 1, 7, 512, 777]) {
    assert.deepEqual(decodeTimes(aligned(crafted, size)), expected, `chunks of ${size} bytes`);
  }
  // A fragment header with a 64-bit size moves as well, and keeps its form.
  const result = alignLateTracks(head(trak(1, 1000, elst([[500, -1], [0, 0]]))));
  assert.deepEqual(result.push(largeBox('moof', traf(1, 10))), largeBox('moof', traf(1, 510)));
  // A box made of its 64-bit header alone passes at once, and the fragment
  // after it still moves.
  assert.deepEqual(result.push(largeBox('free')), largeBox('free'));
  assert.deepEqual(decodeTimes(result.push(concat([largeBox('free'), moof(traf(1, 10))]))), [510]);
  // A chunk that ends inside the 64-bit header of a box after another one.
  const media = largeBox('mdat', new Uint8Array(40));
  const parts = [result.push(concat([box('free'), media.subarray(0, 12)])), result.push(media.subarray(12))];
  assert.deepEqual(concat(parts), concat([box('free'), media]));
  // A 64-bit size too small for its own header: the rest passes unchanged.
  const broken = concat([u32(1), new TextEncoder().encode('free'), u64(15), moof(traf(1, 10))]);
  assert.deepEqual(result.push(broken), broken);
});

test('only fragment headers wait for their end: the media passes as it comes', () => {
  const result = alignLateTracks(head(trak(1, 1000, elst([[500, -1], [0, 0]]))));
  const media = box('mdat', new Uint8Array(100));

  // Half of the media, then the rest.
  assert.deepEqual(result.push(media.subarray(0, 50)), media.subarray(0, 50));
  assert.deepEqual(result.push(media.subarray(50)), media.subarray(50));
  // A box made of its header alone passes at once, and the fragment after it
  // still moves.
  const free = box('free');
  assert.deepEqual(result.push(free), free);
  assert.deepEqual(decodeTimes(result.push(concat([free, moof(traf(1, 10))]))), [510]);
});
