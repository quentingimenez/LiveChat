/**
 * Reads the header of an MP4 stream, enough to feed it to Media Source
 * Extensions.
 *
 * A progressive stream is a fragmented MP4: `ftyp`, then a `moov` whose `mvex`
 * announces the fragments, then `moof`/`mdat` pairs. A `SourceBuffer` needs the
 * codecs of its tracks before the first byte is appended; a plain MP4 (the
 * complete file of a media whose ingestion ended) cannot be appended at all.
 *
 * Pure ES module: no DOM global is touched, so the Node unit tests can load it.
 */

const textDecoder = new TextDecoder('latin1');

export function readUint32(bytes, offset) {
  return ((bytes[offset] << 24) | (bytes[offset + 1] << 16) | (bytes[offset + 2] << 8) | bytes[offset + 3]) >>> 0;
}

/**
 * The whole boxes laid from `start` up to `end`, as `{ type, end, body }`
 * (`body`: first byte after the 8-byte header), and `partial`: the type of the
 * box that starts there but does not fit (`''` when not even its header fits),
 * or `null`. `broken` when a size cannot be a header box (smaller than its
 * header, or a 64-bit or open size, which only media payloads use).
 */
export function childBoxes(bytes, start, end) {
  const boxes = [];
  let offset = start;
  while (offset < end) {
    if (offset + 8 > end) {
      return { boxes, partial: '', broken: false };
    }
    const size = readUint32(bytes, offset);
    const type = textDecoder.decode(bytes.subarray(offset + 4, offset + 8));
    if (size < 8) {
      return { boxes, partial: null, broken: true };
    }
    if (offset + size > end) {
      return { boxes, partial: type, broken: false };
    }
    boxes.push({ type, end: offset + size, body: offset + 8 });
    offset += size;
  }
  return { boxes, partial: null, broken: false };
}

export function findChild(bytes, parent, type, skip = 0) {
  return childBoxes(bytes, parent.body + skip, parent.end).boxes.find((box) => box.type === type) || null;
}

function hex2(value) {
  return value.toString(16).padStart(2, '0');
}

// Fixed fields of a visual sample entry before its child boxes.
const VISUAL_ENTRY_FIELDS = 78;

/**
 * Codec of the first sample entry of a `stsd` box, as `{ codec, audio }`, or
 * `null` for any other codec than the server's: H.264 (named after the
 * profile and level of its `avcC`) and AAC (named AAC-LC: Chromium checks the
 * object type of an `mp4a` track, not its profile).
 */
function sampleEntryCodec(bytes, stsd) {
  // version, flags and entry count
  const [entry] = childBoxes(bytes, stsd.body + 8, stsd.end).boxes;
  if (entry?.type === 'mp4a') {
    return { codec: 'mp4a.40.2', audio: true };
  }
  if (entry?.type !== 'avc1') {
    return null;
  }
  const avcC = findChild(bytes, entry, 'avcC', VISUAL_ENTRY_FIELDS);
  if (!avcC || avcC.body + 4 > avcC.end) {
    return null;
  }
  const profile = [1, 2, 3].map((index) => hex2(bytes[avcC.body + index])).join('');
  return { codec: `avc1.${profile}`, audio: false };
}

// Header boxes a fragmented stream may begin with before its `moov`.
const LEADING_BOXES = ['ftyp', 'free', 'moov'];

/**
 * What the beginning of an MP4 stream says about its tracks.
 *
 * - `{ complete: false }`: the `moov` box is not whole yet, read more bytes;
 * - `{ complete: true, fragmented: false }`: a plain MP4 (or something else
 *   than an MP4): Media Source Extensions cannot take it;
 * - `{ complete: true, fragmented: true, tracks }`: the codec of each track
 *   (`{ codec, audio }`), `null` for a track whose codec is unknown.
 *
 * The boxes are read up to the end of the `moov` only: the media after it
 * may be of any size (64 bits, open to the end of the stream).
 *
 * @param {Uint8Array} bytes first bytes of the stream
 */
export function readInitSegment(bytes) {
  const plain = { complete: true, fragmented: false };
  // Each box is at least 8 bytes long: the walk ends.
  for (let offset = 0; ; ) {
    if (offset + 8 > bytes.length) {
      // The header of the next box is still arriving.
      return { complete: false };
    }
    const size = readUint32(bytes, offset);
    const type = textDecoder.decode(bytes.subarray(offset + 4, offset + 8));
    if (offset === 0 ? type !== 'ftyp' : !LEADING_BOXES.includes(type)) {
      // Media (or anything else) before any header: not a fragmented stream.
      return plain;
    }
    if (size < 8) {
      // A 64-bit or open size, which only media payloads use, or a broken one.
      return plain;
    }
    if (offset + size > bytes.length) {
      // A header box still arriving.
      return { complete: false };
    }
    const box = { type, body: offset + 8, end: offset + size };
    if (type === 'moov') {
      if (!findChild(bytes, box, 'mvex')) {
        return plain;
      }
      const tracks = childBoxes(bytes, box.body, box.end)
        .boxes.filter((child) => child.type === 'trak')
        .map((trak) => {
          const stsd = ['mdia', 'minf', 'stbl', 'stsd'].reduce(
            (parent, child) => (parent ? findChild(bytes, parent, child) : null),
            trak,
          );
          return stsd ? sampleEntryCodec(bytes, stsd) : null;
        });
      return { complete: true, fragmented: true, tracks };
    }
    offset = box.end;
  }
}

/**
 * Media Source Extensions type of a progressive response: `audio/mpeg` for a
 * MP3, `video/mp4; codecs="..."` for a fragmented MP4. `null` while more bytes
 * are needed; `{ unsupported: true }` when the response cannot be appended
 * (a plain MP4, another codec than the server's).
 *
 * @param {string | null} contentType `Content-Type` of the response
 * @param {Uint8Array} bytes first bytes of the response
 * @returns {string | null | { unsupported: true, plain: boolean }}
 */
export function sourceBufferType(contentType, bytes) {
  const mime = contentType?.split(';')[0].trim().toLowerCase();
  if (mime === 'audio/mpeg' || mime === 'audio/mp3') {
    return 'audio/mpeg';
  }
  const read = readInitSegment(bytes);
  if (!read.complete) {
    return null;
  }
  if (!read.fragmented) {
    return { unsupported: true, plain: true };
  }
  if (read.tracks.length === 0 || read.tracks.includes(null)) {
    return { unsupported: true, plain: false };
  }
  const container = read.tracks.every((track) => track.audio) ? 'audio/mp4' : 'video/mp4';
  return `${container}; codecs="${read.tracks.map((track) => track.codec).join(',')}"`;
}
