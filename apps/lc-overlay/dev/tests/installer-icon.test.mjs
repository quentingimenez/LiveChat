// The Windows installer (LiveChat_x.y.z_x64-setup.exe) showed NSIS's default
// icon in the browser's downloads and the Explorer, not the project's: the
// Tauri config gave the icon to the application only (`bundle.icon`), and
// makensis falls back to its own icon when `bundle.windows.nsis.installerIcon`
// is not set; the uninstaller likewise without `uninstallerIcon`.
//
// This file protects that, in the stable and beta configs, the installer and
// the uninstaller use the application's own .ico, and that the check the CI
// runs on the built setup.exe (scripts/check-installer-icon.mjs) tells an
// executable carrying that icon from one carrying another.

import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import test from 'node:test';

import { iconImages, missingIconImages } from '../../scripts/check-installer-icon.mjs';

const OVERLAY = new URL('../../', import.meta.url);
const CONFIGS = ['tauri.conf.json', 'tauri.beta.conf.json'];

const config = (name) => JSON.parse(readFileSync(new URL(name, OVERLAY), 'utf8'));

// An .ico made of the given images (the bytes stand for PNG data).
function ico(images) {
  const header = Buffer.alloc(6 + images.length * 16);
  header.writeUInt16LE(1, 2);
  header.writeUInt16LE(images.length, 4);
  let offset = header.length;
  images.forEach(({ size, data }, i) => {
    const entry = 6 + i * 16;
    header.writeUInt8(size === 256 ? 0 : size, entry);
    header.writeUInt8(size === 256 ? 0 : size, entry + 1);
    header.writeUInt16LE(1, entry + 4);
    header.writeUInt16LE(32, entry + 6);
    header.writeUInt32LE(data.length, entry + 8);
    header.writeUInt32LE(offset, entry + 12);
    offset += data.length;
  });
  return Buffer.concat([header, ...images.map(({ data }) => data)]);
}

const SMALL = { size: 16, data: Buffer.from('\x89PNG project icon 16 px') };
const LARGE = { size: 256, data: Buffer.from('\x89PNG project icon 256 px') };
const PROJECT = ico([SMALL, LARGE]);
const OTHER = ico([{ size: 32, data: Buffer.from('\x89PNG default NSIS icon') }]);

// An executable whose resources hold the images of `icon`.
const exe = (icon) => Buffer.concat([Buffer.from('MZ\x90\x00 stub '), icon, Buffer.from(' tail')]);

for (const name of CONFIGS) {
  test(`${name}: the installer and the uninstaller use the application's icon`, () => {
    const { bundle } = config(name);
    const appIcon = bundle.icon.find((path) => path.endsWith('.ico'));
    assert.ok(appIcon, `${name} lists no .ico in bundle.icon`);
    const nsis = bundle.windows?.nsis ?? {};
    assert.equal(nsis.installerIcon, appIcon, `${name}: bundle.windows.nsis.installerIcon`);
    assert.equal(nsis.uninstallerIcon, appIcon, `${name}: bundle.windows.nsis.uninstallerIcon`);
  });
}

test('the application icon exists and holds the sizes Windows shows', () => {
  const path = config('tauri.conf.json').bundle.windows.nsis.installerIcon;
  const file = new URL(path, OVERLAY);
  assert.ok(existsSync(file), `${path} is missing`);
  const sizes = iconImages(readFileSync(file)).map(({ size }) => size);
  for (const size of [16, 32, 48, 256]) {
    assert.ok(sizes.includes(size), `${path} has no ${size}x${size} image (has ${sizes.join(', ')})`);
  }
});

test('an executable carrying the icon misses none of its images', () => {
  assert.deepEqual(missingIconImages(exe(PROJECT), PROJECT), []);
});

test("an executable with another icon (NSIS's default) misses every image", () => {
  assert.deepEqual(missingIconImages(exe(OTHER), PROJECT), [16, 256]);
});

test('an executable carrying only some sizes reports the others', () => {
  assert.deepEqual(missingIconImages(exe(ico([SMALL])), PROJECT), [256]);
});

test('a file that is not an icon, or an empty one, never passes the check', () => {
  assert.throws(() => missingIconImages(exe(PROJECT), Buffer.from('\x89PNG not an ico')), /not an \.ico/);
  assert.throws(() => missingIconImages(exe(PROJECT), Buffer.alloc(0)), /not an \.ico/);
  assert.throws(() => missingIconImages(exe(PROJECT), ico([])), /without any image/);
  assert.throws(() => missingIconImages(exe(PROJECT), PROJECT.subarray(0, 20)), /truncated/);
  assert.throws(() => missingIconImages(exe(PROJECT), PROJECT.subarray(0, PROJECT.length - 4)), /outside the file/);
});
