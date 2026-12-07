// Global shortcut rows of the device settings. These invariants keep every
// shortcut the shell stores (`ShortcutSettings::entries` in config.rs)
// editable from the « Raccourcis » section, in the shell's order, and make a
// saved shortcut the shell could not register (`shortcut_conflicts_get`) say
// why on its row, without mistaking another level's loss for it.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  lostShortcutMessage,
  OS_REFUSED_MESSAGE,
  SHORTCUT_GROUPS,
  shortcutConflicts,
} from '../../web/app/core/global-shortcuts.js';

const configRs = readFileSync(new URL('../../src/config.rs', import.meta.url), 'utf8');
const settingsView = readFileSync(new URL('../../web/app/views/settings.js', import.meta.url), 'utf8');

// Fields of `ShortcutSettings::entries`, in order.
function shellFields() {
  const body = /pub fn entries\(&self\)[^{]*\{([\s\S]*?)\n {4}\}/.exec(configRs);
  assert.ok(body, 'ShortcutSettings::entries is found in config.rs');
  return [...body[1].matchAll(/\(\s*"shortcuts\.(\w+)"/g)].map((match) => match[1]);
}

const rows = SHORTCUT_GROUPS.flatMap((group) => group.rows);

test('every shortcut the shell stores has one row, in the shell order', () => {
  const fields = shellFields();
  assert.ok(fields.length >= 10, `fields: ${fields}`);
  assert.deepEqual(
    rows.map(([action]) => action),
    fields,
  );
});

test('the soundboard actions have their own group of rows', () => {
  const soundboard = SHORTCUT_GROUPS.find((group) => group.title === 'Soundboard');
  assert.ok(soundboard, 'a « Soundboard » group');
  assert.deepEqual(
    soundboard.rows.map(([action]) => action),
    ['soundboardStop', 'soundboardPause', 'soundboardReplay', 'soundboardRandom', 'soundboardNext', 'soundboardPrevious', 'soundboardSaveReplay'],
  );
});

test('row labels are present and distinct', () => {
  const labels = rows.map(([, label]) => label);
  assert.ok(labels.every((label) => typeof label === 'string' && label.trim().length > 0));
  assert.equal(new Set(labels).size, labels.length);
});

test('a row refused by Windows says so', () => {
  const conflicts = [{ accelerator: 'CommandOrControl+Alt+1', source: 'soundboard_local', reason: 'os_refused' }];
  assert.equal(lostShortcutMessage(conflicts, 'CommandOrControl+Alt+1'), OS_REFUSED_MESSAGE);
  assert.match(OS_REFUSED_MESSAGE, /autre application/);
});

test('a row that lost to a stronger shortcut names it', () => {
  const conflicts = [
    { accelerator: 'CommandOrControl+Shift+B', source: 'shortcut', reason: 'conflict', winner: 'Recharger l’overlay' },
  ];
  assert.equal(
    lostShortcutMessage(conflicts, 'CommandOrControl+Shift+B'),
    'Inactif : ce raccourci est déjà pris par « Recharger l’overlay ».',
  );
});

test('a conflict without a winner falls back to the refusal message', () => {
  const conflicts = [{ accelerator: 'CommandOrControl+1', source: 'shortcut', reason: 'conflict' }];
  assert.equal(lostShortcutMessage(conflicts, 'CommandOrControl+1'), OS_REFUSED_MESSAGE);
});

test('the reason picks the message, not the presence of a winner', () => {
  const conflicts = [
    { accelerator: 'CommandOrControl+3', source: 'shortcut', reason: 'os_refused', winner: 'Ouvrir la board' },
  ];
  assert.equal(lostShortcutMessage(conflicts, 'CommandOrControl+3'), OS_REFUSED_MESSAGE);
});

test('a row without a shortcut never shows a loss, even against a malformed item', () => {
  const conflicts = [
    { source: 'shortcut', reason: 'os_refused' },
    { accelerator: '', source: 'soundboard_local', reason: 'os_refused' },
    { accelerator: null, source: 'shortcut', reason: 'os_refused' },
  ];
  for (const accelerator of [undefined, '', null]) {
    assert.equal(lostShortcutMessage(conflicts, accelerator), null, String(accelerator));
  }
});

test('the loss of another level or of another key leaves the row alone', () => {
  const conflicts = [
    // A board media or a soundboard sound that lost to this very row.
    { accelerator: 'CommandOrControl+1', source: 'media_binding', itemId: 'item-1', reason: 'conflict', winner: 'Ouvrir la board' },
    { accelerator: 'CommandOrControl+1', source: 'soundboard_sound', itemId: 'item-2', reason: 'conflict', winner: 'Ouvrir la board' },
    { accelerator: 'CommandOrControl+2', source: 'shortcut', reason: 'os_refused' },
  ];
  assert.equal(lostShortcutMessage(conflicts, 'CommandOrControl+1'), null);
  assert.equal(lostShortcutMessage(conflicts, null), null);
  assert.equal(lostShortcutMessage([], 'CommandOrControl+2'), null);
});

test('an unexpected payload means no conflict', () => {
  for (const payload of [null, undefined, {}, 'x', 3]) {
    assert.deepEqual(shortcutConflicts(payload), []);
    assert.equal(lostShortcutMessage(payload, 'CommandOrControl+1'), null);
  }
  assert.deepEqual(shortcutConflicts([null, 1, { accelerator: 'A' }]), [{ accelerator: 'A' }]);
});

test('the settings page reads the conflicts and follows their event', () => {
  assert.match(settingsView, /import \{[^}]*SHORTCUT_GROUPS[^}]*\} from '\.\.\/core\/global-shortcuts\.js'/);
  assert.match(settingsView, /invoke\('shortcut_conflicts_get'\)/);
  assert.match(settingsView, /listen\('overlay:\/\/shortcut-conflicts'/);
  assert.match(settingsView, /lostShortcutMessage\(/);
  assert.doesNotMatch(settingsView, /const SHORTCUTS = \[/, 'one list of rows, in core/global-shortcuts.js');
});
