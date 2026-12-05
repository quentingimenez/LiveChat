// Protects the Android pairing card of "Mon profil": the QR codes it draws
// must be readable by a phone, and the pairing link must be the one the
// Android app parses (android/core, Pairing.kt).
//
// The QR encoder is checked by reading its output back with a decoder written
// here from the tables of the standard (format words, alignment positions,
// block layout as literals; log tables for the Galois field), not by redoing
// the encoder's own computation.

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

import { ANDROID_APK_URL, androidPairingLink } from '../../web/app/core/android-pairing.js';
import { personalDeviceKindLabel } from '../../web/app/core/personal-devices.js';
import { encodeQr, QR_QUIET_ZONE, qrSvgPath, qrViewSize } from '../../web/app/core/qr.js';

const PROFILE = readFileSync(new URL('../../web/app/views/profile.js', import.meta.url), 'utf8');

// --- decoder, from the tables of ISO/IEC 18004 ---

// Format words of level M, masks 0 to 7 (annex C), most significant bit first.
const FORMAT_WORDS_M = [
  '101010000010010',
  '101000100100101',
  '101111001111100',
  '101101101001011',
  '100010111111001',
  '100000011001110',
  '100111110010111',
  '100101010100000',
];
// Version words, versions 7 to 10 (annex D).
const VERSION_WORDS = { 7: 0x07c94, 8: 0x085bc, 9: 0x09a99, 10: 0x0a4d3 };
// Centres of the alignment patterns (annex E).
const ALIGNMENT = {
  1: [], 2: [6, 18], 3: [6, 22], 4: [6, 26], 5: [6, 30], 6: [6, 34],
  7: [6, 22, 38], 8: [6, 24, 42], 9: [6, 26, 46], 10: [6, 28, 50],
};
// Level M: error correction codewords per block, then data codewords of each block (table 9).
const BLOCKS_M = {
  1: [10, [16]],
  2: [16, [28]],
  3: [26, [44]],
  4: [18, [32, 32]],
  5: [24, [43, 43]],
  6: [16, [27, 27, 27, 27]],
  7: [18, [31, 31, 31, 31]],
  8: [22, [38, 38, 39, 39]],
  9: [22, [36, 36, 36, 37, 37]],
  10: [26, [43, 43, 43, 43, 44]],
};
const MASK_CONDITIONS = [
  (row, col) => (row + col) % 2 === 0,
  (row) => row % 2 === 0,
  (row, col) => col % 3 === 0,
  (row, col) => (row + col) % 3 === 0,
  (row, col) => (Math.floor(row / 2) + Math.floor(col / 3)) % 2 === 0,
  (row, col) => ((row * col) % 2) + ((row * col) % 3) === 0,
  (row, col) => (((row * col) % 2) + ((row * col) % 3)) % 2 === 0,
  (row, col) => (((row + col) % 2) + ((row * col) % 3)) % 2 === 0,
];

// Galois field GF(256), generator 2, primitive polynomial 0x11d.
const EXP = new Array(510);
const LOG = new Array(256);
for (let i = 0, value = 1; i < 255; i += 1) {
  EXP[i] = value;
  EXP[i + 255] = value;
  LOG[value] = i;
  value <<= 1;
  if (value & 0x100) {
    value ^= 0x11d;
  }
}
const gfMultiply = (a, b) => (a === 0 || b === 0 ? 0 : EXP[LOG[a] + LOG[b]]);

function isFunctionModule(version, row, col) {
  const size = version * 4 + 17;
  if (row === 6 || col === 6) {
    return true; // timing
  }
  if ((row <= 8 && col <= 8) || (row <= 8 && col >= size - 8) || (row >= size - 8 && col <= 8)) {
    return true; // finders, separators, format
  }
  if (version >= 7 && ((row <= 5 && col >= size - 11) || (col <= 5 && row >= size - 11))) {
    return true; // version
  }
  const centres = ALIGNMENT[version];
  for (const r of centres) {
    for (const c of centres) {
      const onFinder = (r === 6 && c === 6) || (r === 6 && c === size - 7) || (r === size - 7 && c === 6);
      if (!onFinder && Math.abs(row - r) <= 2 && Math.abs(col - c) <= 2) {
        return true;
      }
    }
  }
  return false;
}

// Reads a QR code back: returns the decoded bytes, after checking the format
// word, the version word and every Reed-Solomon block.
function decode(qr) {
  const { modules, size } = qr;
  const version = (size - 17) / 4;
  assert.ok(Number.isInteger(version) && BLOCKS_M[version], `unexpected size ${size}`);
  const at = (row, col) => (modules[row][col] ? 1 : 0);

  // Format word, copy around the top left finder, most significant bit first.
  const formatCells = [
    [8, 0], [8, 1], [8, 2], [8, 3], [8, 4], [8, 5], [8, 7], [8, 8],
    [7, 8], [5, 8], [4, 8], [3, 8], [2, 8], [1, 8], [0, 8],
  ];
  const format = formatCells.map(([row, col]) => at(row, col)).join('');
  const mask = FORMAT_WORDS_M.indexOf(format);
  assert.notEqual(mask, -1, `format word ${format} is not a level M word`);
  // Second copy: bottom left column then top right row.
  const second = [];
  for (let row = size - 1; row >= size - 7; row -= 1) {
    second.push(at(row, 8));
  }
  for (let col = size - 8; col < size; col += 1) {
    second.push(at(8, col));
  }
  assert.equal(second.join(''), format, 'the two copies of the format word differ');
  assert.equal(at(size - 8, 8), 1, 'the dark module is missing');

  if (version >= 7) {
    let bottomLeft = 0;
    let topRight = 0;
    for (let i = 17; i >= 0; i -= 1) {
      bottomLeft = (bottomLeft << 1) | at(size - 11 + (i % 3), Math.floor(i / 3));
      topRight = (topRight << 1) | at(Math.floor(i / 3), size - 11 + (i % 3));
    }
    assert.equal(bottomLeft, VERSION_WORDS[version], 'bottom left version word');
    assert.equal(topRight, VERSION_WORDS[version], 'top right version word');
  }

  // Data modules, in placement order, unmasked.
  const bits = [];
  let upward = true;
  for (let right = size - 1; right > 0; right -= 2) {
    if (right === 6) {
      right -= 1;
    }
    for (let step = 0; step < size; step += 1) {
      const row = upward ? size - 1 - step : step;
      for (const col of [right, right - 1]) {
        if (!isFunctionModule(version, row, col)) {
          bits.push(at(row, col) ^ (MASK_CONDITIONS[mask](row, col) ? 1 : 0));
        }
      }
    }
    upward = !upward;
  }
  const [eccPerBlock, dataPerBlock] = BLOCKS_M[version];
  const total = dataPerBlock.reduce((sum, length) => sum + length + eccPerBlock, 0);
  assert.ok(bits.length >= total * 8 && bits.length < total * 8 + 8, `${bits.length} data modules for ${total} codewords`);
  const codewords = [];
  for (let i = 0; i < total; i += 1) {
    codewords.push(parseInt(bits.slice(i * 8, i * 8 + 8).join(''), 2));
  }

  // De-interleave: data codewords column by column, then error correction.
  const blocks = dataPerBlock.map(() => ({ data: [], ecc: [] }));
  let next = 0;
  for (let i = 0; i < Math.max(...dataPerBlock); i += 1) {
    blocks.forEach((block, index) => {
      if (i < dataPerBlock[index]) {
        block.data.push(codewords[next]);
        next += 1;
      }
    });
  }
  for (let i = 0; i < eccPerBlock; i += 1) {
    for (const block of blocks) {
      block.ecc.push(codewords[next]);
      next += 1;
    }
  }
  // A valid Reed-Solomon codeword has a zero syndrome at 2^0 … 2^(n-1).
  blocks.forEach((block, index) => {
    const word = [...block.data, ...block.ecc];
    for (let power = 0; power < eccPerBlock; power += 1) {
      const syndrome = word.reduce((sum, value) => gfMultiply(sum, EXP[power]) ^ value, 0);
      assert.equal(syndrome, 0, `block ${index}: syndrome ${power} is not zero`);
    }
  });

  const stream = blocks.flatMap((block) => block.data).map((byte) => byte.toString(2).padStart(8, '0')).join('');
  assert.equal(stream.slice(0, 4), '0100', 'byte mode expected');
  const countBits = version <= 9 ? 8 : 16;
  const count = parseInt(stream.slice(4, 4 + countBits), 2);
  const bytes = [];
  for (let i = 0; i < count; i += 1) {
    const from = 4 + countBits + i * 8;
    bytes.push(parseInt(stream.slice(from, from + 8), 2));
  }
  const rest = stream.slice(4 + countBits + count * 8);
  assert.match(rest, /^0000(?:1110110000010001)*(?:11101100)?$/, 'terminator and padding');
  return { version, mask, text: new TextDecoder().decode(Uint8Array.from(bytes)) };
}

// --- QR encoder ---

test('a QR code reads back as the text it was given, for every size the card can need', () => {
  const seen = new Set();
  for (const length of [0, 1, 14, 15, 26, 27, 42, 43, 62, 63, 84, 85, 106, 107, 122, 123, 152, 153, 180, 181, 213]) {
    const text = Array.from({ length }, (_, i) => String.fromCharCode(33 + ((i * 7) % 90))).join('');
    const qr = encodeQr(text);
    const read = decode(qr);
    assert.equal(read.text, text, `length ${length}`);
    assert.equal(qr.version, read.version);
    assert.equal(qr.mask, read.mask);
    seen.add(read.version);
  }
  // The capacities of level M (table 7): the smallest version that fits is used.
  assert.deepEqual([...seen].sort((a, b) => a - b), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
  assert.equal(encodeQr('x'.repeat(14)).version, 1);
  assert.equal(encodeQr('x'.repeat(15)).version, 2);
  assert.equal(encodeQr('x'.repeat(152)).version, 8);
  assert.equal(encodeQr('x'.repeat(153)).version, 9);
  assert.equal(encodeQr('x'.repeat(180)).version, 9);
  assert.equal(encodeQr('x'.repeat(181)).version, 10);
  assert.equal(encodeQr('x'.repeat(213)).version, 10);
  assert.equal(encodeQr('x'.repeat(214)).version, 11);
});

test('the real links of the card read back, accents included', () => {
  const link = androidPairingLink('https://livechat.example.org/some/long/prefix/of/a/reverse/proxy', 'ABCDEFGH');
  for (const text of [ANDROID_APK_URL, link, 'Été à Noël — ça marche']) {
    assert.equal(decode(encodeQr(text)).text, text);
  }
});

test('a QR code carries the patterns a scanner looks for', () => {
  const qr = encodeQr(ANDROID_APK_URL);
  const { size, modules } = qr;
  assert.equal(modules.length, size);
  assert.ok(modules.every((row) => row.length === size));
  const finder = ['1111111', '1000001', '1011101', '1011101', '1011101', '1000001', '1111111'];
  for (const [top, left] of [[0, 0], [0, size - 7], [size - 7, 0]]) {
    finder.forEach((line, dy) => {
      const drawn = modules[top + dy].slice(left, left + 7).map((dark) => (dark ? '1' : '0')).join('');
      assert.equal(drawn, line, `finder at ${top},${left}, line ${dy}`);
    });
  }
  // Light separators around the top left finder, alternating timing lines.
  for (let i = 0; i < 8; i += 1) {
    assert.equal(modules[7][i], false);
    assert.equal(modules[i][7], false);
  }
  for (let i = 8; i < size - 8; i += 1) {
    assert.equal(modules[6][i], i % 2 === 0, `timing row at ${i}`);
    assert.equal(modules[i][6], i % 2 === 0, `timing column at ${i}`);
  }
  // Alignment pattern of this version, bottom right: dark centre, light ring, dark ring.
  const centre = size - 7;
  assert.equal(modules[centre][centre], true);
  assert.equal(modules[centre - 1][centre], false);
  assert.equal(modules[centre + 1][centre + 1], false);
  assert.equal(modules[centre - 2][centre - 2], true);
  assert.equal(modules[centre + 2][centre], true);
});

test('the mask is chosen, not fixed', () => {
  const masks = new Set();
  for (let i = 0; i < 60; i += 1) {
    masks.add(encodeQr(`https://example.org/${i}/${'a'.repeat(i)}`).mask);
  }
  assert.ok(masks.size >= 4, `only masks ${[...masks]} were ever chosen`);
});

test('a text too long for a QR code is refused instead of drawing a wrong one', () => {
  // Version 40, level M, byte mode: 2331 bytes.
  assert.equal(encodeQr('x'.repeat(2331)).version, 40);
  assert.equal(encodeQr('x'.repeat(2332)), null);
});

test('the SVG path draws exactly the dark modules, inside the quiet zone', () => {
  const qr = encodeQr(ANDROID_APK_URL);
  const drawn = Array.from({ length: qr.size }, () => new Array(qr.size).fill(false));
  const path = qrSvgPath(qr);
  const runs = [...path.matchAll(/M(\d+),(\d+)h(\d+)v1h-(\d+)z/g)];
  assert.equal(runs.map((run) => run[0]).join(''), path, 'the path only holds one-module-high rectangles');
  for (const [, x, y, width, back] of runs) {
    assert.equal(width, back);
    for (let i = 0; i < Number(width); i += 1) {
      const col = Number(x) - QR_QUIET_ZONE + i;
      const row = Number(y) - QR_QUIET_ZONE;
      assert.equal(drawn[row][col], false, 'a module is drawn twice');
      drawn[row][col] = true;
    }
  }
  assert.deepEqual(drawn, qr.modules);
  assert.equal(QR_QUIET_ZONE, 4, 'the standard asks for four light modules around the code');
  assert.equal(qrViewSize(qr), qr.size + 8);
});

// --- pairing link ---

test('the pairing link is the one the Android app parses', () => {
  // Same vector as PairingTest.kt in android/core.
  assert.equal(
    androidPairingLink('https://live.example/api', 'abcd2345'),
    'livechat://pair?server=https%3A%2F%2Flive.example%2Fapi&code=ABCD2345',
  );
  assert.equal(
    androidPairingLink(' https://live.example/ ', 'K7QXM2PD'),
    'livechat://pair?server=https%3A%2F%2Flive.example&code=K7QXM2PD',
  );
  assert.equal(
    androidPairingLink('https://live.example:8443/a b&c=d', 'A'),
    'livechat://pair?server=https%3A%2F%2Flive.example%3A8443%2Fa%20b%26c%3Dd&code=A',
  );
});

test('no pairing link when the app would refuse it', () => {
  // The app only talks to an https server: a QR code it rejects would be a dead end.
  assert.equal(androidPairingLink('http://127.0.0.1:8099', 'ABCD2345'), null);
  assert.equal(androidPairingLink('https://', 'ABCD2345'), null);
  assert.equal(androidPairingLink('livechat.example', 'ABCD2345'), null);
  assert.equal(androidPairingLink('', 'ABCD2345'), null);
  assert.equal(androidPairingLink(undefined, 'ABCD2345'), null);
  assert.equal(androidPairingLink('https://live.example', ''), null);
  assert.equal(androidPairingLink('https://live.example', 'AB-CD'), null);
  assert.equal(androidPairingLink('https://live.example', 'A'.repeat(33)), null);
  assert.notEqual(androidPairingLink('https://live.example', 'A'.repeat(32)), null);
  assert.equal(androidPairingLink('https://live.example', null), null);
});

test('the install link points at the rolling Android release', () => {
  assert.equal(
    ANDROID_APK_URL,
    'https://github.com/quentingimenez/LiveChat/releases/download/android-latest/livechat-android.apk',
  );
  // The release workflow publishes that very file name on that very tag.
  const workflow = readFileSync(new URL('../../../../.github/workflows/android.yml', import.meta.url), 'utf8');
  assert.match(workflow, /tag_name: android-latest/);
  assert.match(workflow, /dist\/latest\/livechat-android\.apk/);
});

// --- card and device list ---

test('an Android phone is named as such in the device list', () => {
  assert.equal(personalDeviceKindLabel('android'), 'Android');
});

test('the Android card reuses the extension pairing code and draws both QR codes', () => {
  const card = PROFILE.slice(PROFILE.indexOf('// --- Android app ---'), PROFILE.indexOf('// --- personal devices ---'));
  assert.ok(card.length > 0, 'the Android block is missing from profile.js');
  assert.match(card, /api\('POST', '\/overlay\/ingest-code'\)/);
  assert.match(card, /androidPairingLink\(body\.apiBaseUrl, body\.code\)/);
  assert.match(card, /ANDROID_APK_URL/);
  // The code is never sent to a QR service: both codes come from the embedded encoder.
  assert.ok(!/https?:\/\/[^'"\s]*(qr|chart)/i.test(PROFILE), 'no outside QR service');
  // A server the app would refuse gets an explanation, not a dead QR code.
  assert.match(card, /if \(!link\)/);
  // Shown to members who may send media, like the extension and iOS cards.
  assert.equal(PROFILE.match(/can\('play'\)\s*\?\s*h\(/g).length, 3);
  assert.match(PROFILE, /h\('p', \{ class: 'profile-device-title' \}, 'Android'\)/);
});
