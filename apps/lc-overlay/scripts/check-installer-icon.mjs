// Checks that a Windows executable carries the images of an .ico file.
//
// makensis copies each image of `MUI_ICON` / `MUI_UNICON` byte for byte into
// the RT_ICON resources of the installer and of the uninstaller it writes.
// An installer built without `installerIcon` carries NSIS's default icon
// instead, so none of the project icon's images is found in it.
//
//   node apps/lc-overlay/scripts/check-installer-icon.mjs <icon.ico> <file.exe>...
//
// Exit code 0 when every executable carries every image, 1 otherwise.

import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const HEADER = 6;
const ENTRY = 16;

// The images of an .ico file: [{ size, data }], data being the bytes as
// stored (PNG or DIB). Throws on anything that is not an icon with at least
// one image, so a broken file can never pass the check by having nothing to
// look for.
export function iconImages(ico) {
  if (ico.length < HEADER || ico.readUInt16LE(0) !== 0 || ico.readUInt16LE(2) !== 1) {
    throw new Error('not an .ico file (expected reserved 0, type 1)');
  }
  const count = ico.readUInt16LE(4);
  if (count === 0) throw new Error('.ico file without any image');
  if (ico.length < HEADER + count * ENTRY) throw new Error('.ico directory is truncated');
  const images = [];
  for (let i = 0; i < count; i += 1) {
    const entry = HEADER + i * ENTRY;
    const size = ico.readUInt8(entry) || 256;
    const length = ico.readUInt32LE(entry + 8);
    const offset = ico.readUInt32LE(entry + 12);
    if (length === 0 || offset + length > ico.length) {
      throw new Error(`.ico image ${size}x${size} points outside the file`);
    }
    images.push({ size, data: ico.subarray(offset, offset + length) });
  }
  return images;
}

// Sizes of the .ico images that the executable does not carry.
export function missingIconImages(exe, ico) {
  return iconImages(ico)
    .filter(({ data }) => exe.indexOf(data) === -1)
    .map(({ size }) => size);
}

function main([icoPath, ...exePaths]) {
  if (!icoPath || exePaths.length === 0) {
    console.error('usage: check-installer-icon.mjs <icon.ico> <file.exe>...');
    return 2;
  }
  const ico = readFileSync(icoPath);
  let failed = false;
  for (const exePath of exePaths) {
    const missing = missingIconImages(readFileSync(exePath), ico);
    if (missing.length === 0) {
      console.log(`${exePath}: icon of ${icoPath} present`);
    } else {
      failed = true;
      console.error(
        `${exePath}: icon of ${icoPath} absent (missing images: ${missing.map((s) => `${s}x${s}`).join(', ')})`,
      );
    }
  }
  return failed ? 1 : 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = main(process.argv.slice(2));
}
