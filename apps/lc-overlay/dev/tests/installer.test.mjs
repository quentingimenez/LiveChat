// The Windows installer is a fork of tauri-cli's NSIS template
// (apps/lc-overlay/installer/). Its behaviour is tested for real by
// scripts/smoke-installer.ps1; this file protects what it shares with files
// that change without it:
//
// - tauri-cli: another version may expect another template;
// - the two channels, stable and beta, which use the same installer;
// - the application: the installer and the settings page write the same
//   start-with-Windows entry, and the uninstaller removes the application's
//   own settings folder;
// - its texts, and its palette written in three colour notations.

import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import test from 'node:test';

const OVERLAY = new URL('../../', import.meta.url);
const read = (path) => readFileSync(new URL(path, OVERLAY), 'utf8');
// NSIS comments start with « ; » at the start of a line or after a space.
const code = (path) => read(path).replace(/(^|\s);.*$/gm, '$1');

const SCRIPTS = ['installer.nsi', 'hooks.nsh', 'theme.nsh', 'options.nsh', 'pages.nsh'];
const CONFIGS = ['tauri.conf.json', 'tauri.beta.conf.json'];
const nsis = (name) => JSON.parse(read(name)).bundle.windows.nsis;

function match(text, pattern, what) {
  const found = text.match(pattern);
  assert.ok(found, `${what} not found`);
  return found[1];
}

test('the template comes from the tauri-cli version the CI installs', () => {
  const template = match(read('installer/installer.nsi'), /template of tauri-cli (\S+)/, 'version in installer.nsi');
  const workflow = readFileSync(new URL('../../.github/workflows/overlay-tauri.yml', OVERLAY), 'utf8');
  const ci = match(workflow, /TAURI_CLI_VERSION: "([^"]+)"/, 'TAURI_CLI_VERSION');
  assert.equal(
    template,
    ci,
    'compare installer/installer.nsi with the template of the new tauri-cli, then update the version in its header',
  );
});

test('the stable app and the beta use the same installer', () => {
  const [stable, beta] = CONFIGS.map(nsis);
  assert.deepEqual(beta, stable);
  for (const path of [stable.template, stable.installerHooks, ...Object.values(stable.customLanguageFiles)]) {
    assert.ok(existsSync(new URL(path, OVERLAY)), `${path} is missing`);
  }
  assert.deepEqual(stable.languages, Object.keys(stable.customLanguageFiles));
});

test('every text is written once, and used', () => {
  const written = [...code('installer/french.nsh').matchAll(/^LangString (\w+) /gm)].map(([, name]) => name);
  const used = new Set(SCRIPTS.flatMap((path) => [...code(`installer/${path}`).matchAll(/\$\((\w+)\)/g)].map(([, name]) => name)));
  assert.ok(written.length > 20, `only ${written.length} texts found in french.nsh`);
  assert.deepEqual([...new Set(written)], written, 'a text is defined twice');
  assert.deepEqual([...used].filter((name) => !written.includes(name)), [], 'texts used but not written');
  assert.deepEqual(written.filter((name) => !used.has(name)), [], 'texts written but not used');
});

test('the installer starts LiveChat with Windows exactly as the settings page does', () => {
  const argument = match(read('src/lib.rs'), /\.args\(\["([^"]+)"\]\)/, 'argument of the autostart plugin');
  const value = match(
    code('installer/options.nsh'),
    /WriteRegStr HKCU "\$\{RUN_KEY\}" "\$\{PRODUCTNAME\}" '([^']+)'/,
    'Run value of the installer',
  );
  assert.equal(value, `"\${APP_EXE}" ${argument}`);
});

test("the uninstaller removes the application's settings folder", () => {
  const app = match(read('src/config.rs'), /const CONFIG_DIR_NAME: &str = "([^"]+)"/, 'CONFIG_DIR_NAME in config.rs');
  const installer = match(code('installer/installer.nsi'), /!define CONFIG_DIR_NAME "([^"]+)"/, 'CONFIG_DIR_NAME');
  assert.equal(installer, app);
});

test('a colour is the same in its three notations', () => {
  const colours = {};
  for (const [, notation, name, hex] of code('installer/theme.nsh').matchAll(
    /^!define (COLOR|GDI|ARGB)_(\w+) "?(?:0x)?([0-9A-F]{6,8})"?\s*$/gm,
  )) {
    const rgb = {
      COLOR: hex,
      GDI: hex.replace(/^(..)(..)(..)$/, '$3$2$1'),
      ARGB: hex.replace(/^FF/, ''),
    }[notation];
    (colours[name] ??= {})[notation] = rgb;
  }
  const shared = Object.entries(colours).filter(([, values]) => Object.keys(values).length > 1);
  assert.ok(shared.length >= 5, `only ${shared.length} colours in several notations`);
  for (const [name, values] of shared) {
    assert.equal(new Set(Object.values(values)).size, 1, `${name}: ${JSON.stringify(values)}`);
  }
});
