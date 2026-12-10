// The header of a progressive response decides how the overlay plays it: a
// fragmented MP4 goes to a Media Source buffer typed with the codecs of its
// tracks, a plain MP4 (the complete file of a ready media) is handed to the
// element, and a header still arriving waits for more bytes. Real headers
// written by ffmpeg with the server's flags, and synthetic boxes for the
// other codecs and malformed input.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { readInitSegment, sourceBufferType } from '../../web/app/core/mp4-init.js';

function fixture(name) {
  return new Uint8Array(readFileSync(new URL(`../fixtures/${name}`, import.meta.url)));
}

// `ftyp` + `moov` of `frag_keyframe+empty_moov+delay_moov+default_base_moof`
// outputs (H.264 high profile level 1.3, AAC-LC 192k).
const AV_HEAD = fixture('progressive-av-head.mp4');
const VIDEO_HEAD = fixture('progressive-video-head.mp4');
// A faststart MP4: its `moov` has no `mvex`.
const PLAIN = fixture('sample.mp4');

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

function box(type, ...parts) {
  const body = concat(parts);
  const bytes = new Uint8Array(8 + body.length);
  new DataView(bytes.buffer).setUint32(0, bytes.length);
  bytes.set(new TextEncoder().encode(type), 4);
  bytes.set(body, 8);
  return bytes;
}

const zeros = (length) => new Uint8Array(length);
const ftyp = () => box('ftyp', new TextEncoder().encode('isom'), zeros(4));

function trak(entry) {
  const stsd = box('stsd', [0, 0, 0, 0, 0, 0, 0, 1], entry);
  return box('trak', box('tkhd', zeros(84)), box('mdia', box('minf', box('stbl', stsd))));
}

function moov(traks, { fragmented = true } = {}) {
  return box('moov', box('mvhd', zeros(100)), ...traks, ...(fragmented ? [box('mvex', box('trex', zeros(24)))] : []));
}

const avc = (profile, constraints, level) =>
  box('avc1', zeros(78), box('avcC', [1, profile, constraints, level, 0xff, 0xe1]));
const mp4a = () => box('mp4a', zeros(28), box('esds', zeros(4)));
const head = (...entries) => concat([ftyp(), moov(entries.map(trak))]);
const PLAIN_RESULT = { complete: true, fragmented: false };

test('the server header gives the exact codecs of its tracks', () => {
  assert.deepEqual(readInitSegment(AV_HEAD), {
    complete: true,
    fragmented: true,
    tracks: [
      { codec: 'avc1.64000d', audio: false },
      { codec: 'mp4a.40.2', audio: true },
    ],
  });
  assert.equal(sourceBufferType('video/mp4', AV_HEAD), 'video/mp4; codecs="avc1.64000d,mp4a.40.2"');
  assert.equal(sourceBufferType('video/mp4', VIDEO_HEAD), 'video/mp4; codecs="avc1.64000d"');
  assert.equal(sourceBufferType('video/mp4', head(avc(0x4d, 0x40, 0x1f))), 'video/mp4; codecs="avc1.4d401f"');
});

test('a header still arriving asks for more bytes', () => {
  for (let length = 0; length < AV_HEAD.length; length += 1) {
    const read = readInitSegment(AV_HEAD.subarray(0, length));
    assert.deepEqual(read, { complete: false }, `${length} bytes`);
    assert.equal(sourceBufferType('video/mp4', AV_HEAD.subarray(0, length)), null, `${length} bytes`);
  }
});

test('media bytes after the header change nothing', () => {
  const withMedia = concat([AV_HEAD, box('moof', zeros(16)), box('mdat', zeros(64))]);
  assert.equal(sourceBufferType('video/mp4', withMedia), 'video/mp4; codecs="avc1.64000d,mp4a.40.2"');
});

test('the media after the header may have any size', () => {
  // ffmpeg may write the size of a box after the header in 64 bits, and a box
  // may run to the end of the stream: only the header is read, whatever was
  // received after it.
  const type = new TextEncoder().encode('mdat');
  const wide = concat([[0, 0, 0, 1], type, [0, 0, 0, 0, 0, 0, 0, 48], zeros(32)]);
  const open = concat([[0, 0, 0, 0], type, zeros(32)]);
  const fragment = box('moof', zeros(16));
  const expected = 'video/mp4; codecs="avc1.64000d,mp4a.40.2"';
  for (const [name, media] of [['64-bit', wide], ['open', open]]) {
    for (const stream of [concat([AV_HEAD, fragment, media, fragment]), concat([AV_HEAD, media])]) {
      for (let length = AV_HEAD.length; length <= stream.length; length += 1) {
        const bytes = stream.subarray(0, length);
        assert.equal(sourceBufferType('video/mp4', bytes), expected, `${name} box, ${length} bytes`);
        assert.equal(readInitSegment(bytes).tracks.length, 2, `${name} box, ${length} bytes`);
      }
    }
  }
});

test('a complete file cannot be appended and is reported as plain', () => {
  assert.deepEqual(readInitSegment(PLAIN), PLAIN_RESULT);
  assert.deepEqual(sourceBufferType('video/mp4', PLAIN), { unsupported: true, plain: true });
  const synthetic = concat([ftyp(), moov([trak(avc(0x64, 0, 0x28))], { fragmented: false })]);
  assert.deepEqual(readInitSegment(synthetic), PLAIN_RESULT);
});

test('media before any header is not a fragmented stream', () => {
  assert.deepEqual(readInitSegment(concat([ftyp(), box('mdat', zeros(32))])), PLAIN_RESULT);
  assert.deepEqual(readInitSegment(concat([ftyp(), box('moof', zeros(8))])), PLAIN_RESULT);
  // A media box still arriving.
  assert.deepEqual(readInitSegment(concat([ftyp(), box('mdat', zeros(32))]).subarray(0, 40)), PLAIN_RESULT);
});

test('something that is not an MP4 is reported as plain', () => {
  const html = new TextEncoder().encode('<!DOCTYPE html><html><body>oops</body></html>');
  assert.deepEqual(readInitSegment(html), PLAIN_RESULT);
  assert.deepEqual(readInitSegment(concat([box('free', zeros(4)), ftyp()])), PLAIN_RESULT, 'no ftyp first');
  // A box shorter than its own header.
  assert.deepEqual(readInitSegment(new Uint8Array([0, 0, 0, 7, 0x66, 0x74, 0x79, 0x70])), PLAIN_RESULT);
});

test('a box size only media payloads use is not a header', () => {
  for (const size of [0, 1]) {
    const odd = box('free', zeros(8));
    new DataView(odd.buffer).setUint32(0, size);
    const bytes = concat([ftyp(), odd, moov([trak(avc(0x4d, 0x40, 0x1f))])]);
    assert.deepEqual(readInitSegment(bytes), PLAIN_RESULT, `size ${size}`);
  }
  // The smallest box is its header alone.
  assert.equal(sourceBufferType('video/mp4', concat([ftyp(), box('free'), head(avc(0x4d, 0x40, 0x1f)).subarray(ftyp().length)])), 'video/mp4; codecs="avc1.4d401f"');
});

test('free space before the header is skipped', () => {
  const withFree = concat([ftyp(), box('free', zeros(8)), moov([trak(avc(0x42, 0xc0, 0x1e))])]);
  assert.equal(sourceBufferType('video/mp4', withFree), 'video/mp4; codecs="avc1.42c01e"');
  assert.equal(sourceBufferType('video/mp4', withFree.subarray(0, 30)), null, 'the free box is still arriving');
});

test('an audio track alone is typed as audio', () => {
  assert.equal(sourceBufferType('audio/mp4', head(mp4a())), 'audio/mp4; codecs="mp4a.40.2"');
});

test('codecs the server does not write cannot be appended', () => {
  // An H.264 entry with in-band parameters carries a configuration too.
  const avc3 = box('avc3', zeros(78), box('avcC', [1, 0x64, 0, 0x28]));
  for (const entry of [avc3, box('hvc1', zeros(78)), box('Opus', zeros(28)), box('ac-3', zeros(28))]) {
    assert.deepEqual(sourceBufferType('video/mp4', head(entry)), { unsupported: true, plain: false });
  }
  const mixed = head(avc(0x64, 0, 0x28), box('ac-3', zeros(28)));
  assert.deepEqual(readInitSegment(mixed).tracks, [{ codec: 'avc1.640028', audio: false }, null]);
  assert.deepEqual(sourceBufferType('video/mp4', mixed), { unsupported: true, plain: false });
  assert.deepEqual(sourceBufferType('video/mp4', concat([ftyp(), moov([])])), { unsupported: true, plain: false });
  // A track whose description lists no entry.
  const noEntry = box('trak', box('mdia', box('minf', box('stbl', box('stsd', zeros(8))))));
  assert.deepEqual(sourceBufferType('video/mp4', concat([ftyp(), moov([noEntry])])), { unsupported: true, plain: false });
});

test('a H.264 track without its configuration cannot be appended', () => {
  const unsupported = { unsupported: true, plain: false };
  assert.deepEqual(sourceBufferType('video/mp4', head(box('avc1', zeros(78)))), unsupported);
  const short = box('avc1', zeros(78), box('avcC', [1, 0x64, 0]));
  assert.deepEqual(sourceBufferType('video/mp4', head(short)), unsupported);
  const exact = box('avc1', zeros(78), box('avcC', [1, 0x64, 0, 0x28]));
  assert.equal(sourceBufferType('video/mp4', head(exact)), 'video/mp4; codecs="avc1.640028"');
  // The configuration comes after the fixed fields of the entry.
  const early = box('avc1', box('avcC', [1, 0x64, 0, 0x28]), zeros(70));
  assert.deepEqual(sourceBufferType('video/mp4', head(early)), unsupported);
});

test('a MP3 stream needs no header', () => {
  assert.equal(sourceBufferType('audio/mpeg', new Uint8Array([0xff, 0xfb])), 'audio/mpeg');
  assert.equal(sourceBufferType('Audio/MP3; charset=binary', new Uint8Array()), 'audio/mpeg');
  assert.equal(sourceBufferType('audio/mpeg ; charset=binary', new Uint8Array()), 'audio/mpeg');
  assert.equal(sourceBufferType(null, AV_HEAD), 'video/mp4; codecs="avc1.64000d,mp4a.40.2"');
  assert.equal(sourceBufferType('video/mp4; codecs="audio/mpeg"', AV_HEAD), 'video/mp4; codecs="avc1.64000d,mp4a.40.2"');
});
