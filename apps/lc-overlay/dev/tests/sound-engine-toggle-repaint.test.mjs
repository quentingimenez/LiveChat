// Protects the « Soundboard » settings switches that show or hide other rows
// (« Écouter dans le casque » → « Sortie » and « Volume dans le casque »,
// « Push-to-talk » → « Touche » and « Relâcher après »): the click leaves the
// focus on the switch, and the page used to skip its repaint while a settings
// control had the focus, so the rows only changed after a reload. The real
// settings page is painted in a fake DOM, the switch is clicked with the focus
// on it, and the rows must follow at once, with the focus still on the switch.
// Every other switch keeps the old rule (no repaint under a focused control),
// and a save that lands once the settings are left paints nothing.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { installFakeSettingsDom } from './helpers/fake-settings-dom.mjs';

// The shell: keeps the device settings and merges every `settings_set` patch
// into them, as settings_set does. While `holdSave` is set, the answer waits
// for it to be released.
let deviceSettings = {
  soundboard: { monitor: false, pushToTalk: false },
};
let holdSave = null;
const { view, byId } = installFakeSettingsDom(async (command, args) => {
  if (command === 'settings_get') {
    return deviceSettings;
  }
  if (command === 'settings_set') {
    if (holdSave) {
      await holdSave.promise;
    }
    const patch = args.payload;
    deviceSettings = {
      ...deviceSettings,
      ...patch,
      soundboard: { ...deviceSettings.soundboard, ...(patch.soundboard || {}) },
    };
    return { ok: true, settings: deviceSettings };
  }
  if (command === 'soundboard_outputs_get') {
    return { outputs: [] };
  }
  // Any other status: an empty answer, read once (a `null` one is asked for
  // again on every paint).
  return {};
});

const { state } = await import('../../web/app/core/state.js');
const { renderView } = await import('../../web/app/views/view.js');
const { loadDeviceSettings } = await import('../../web/app/views/settings.js');

state.page = 'settings';
await loadDeviceSettings();

// Clicks a switch the way a user does: the focus lands on it, then `change`.
// `focus: false` is a change with the focus elsewhere (nothing focused).
async function click(id, { focus = true } = {}) {
  const box = byId(id);
  assert.ok(box, `switch #${id} not painted`);
  if (focus) {
    box.focus();
  } else {
    document.activeElement = null;
  }
  box.checked = !box.checked;
  await Promise.all((box.listeners.change || []).map((handler) => handler({ target: box })));
  // settings_set is answered on a later tick.
  await new Promise((resolve) => setImmediate(resolve));
}

test('« Écouter dans le casque » shows and hides its rows at once', async () => {
  renderView();
  assert.equal(byId('settings-soundboard-output'), null, 'monitor off: no output row');

  await click('settings-soundboard-monitor');
  assert.equal(deviceSettings.soundboard.monitor, true, 'the change is saved');
  assert.ok(byId('settings-soundboard-output'), 'monitor on: the output row is shown without a reload');
  assert.ok(byId('settings-soundboard-monitor-volume'), 'monitor on: the headphones volume is shown');
  assert.equal(document.activeElement, byId('settings-soundboard-monitor'), 'the focus stays on the switch');
  assert.deepEqual(document.lastFocusOptions, { preventScroll: true }, 'the focus put back does not scroll the page');

  await click('settings-soundboard-monitor');
  assert.equal(deviceSettings.soundboard.monitor, false);
  assert.equal(byId('settings-soundboard-output'), null, 'monitor off again: the output row is gone');
  assert.equal(byId('settings-soundboard-monitor-volume'), null);
});

test('« Push-to-talk » shows and hides its rows at once', async () => {
  renderView();
  assert.equal(byId('settings-soundboard-ptt-release'), null);

  await click('settings-soundboard-ptt');
  assert.equal(deviceSettings.soundboard.pushToTalk, true);
  assert.ok(byId('settings-soundboard-ptt-release'), 'push-to-talk on: its rows are shown without a reload');
  assert.equal(document.activeElement, byId('settings-soundboard-ptt'), 'the focus stays on the switch');

  await click('settings-soundboard-ptt');
  assert.equal(byId('settings-soundboard-ptt-release'), null);
});

test('a switch that changes no row still leaves the page alone while focused', async () => {
  renderView();
  const before = byId('settings-soundboard-mute-voice');
  await click('settings-soundboard-mute-voice');
  assert.equal(deviceSettings.soundboard.muteVoice, true, 'the change is saved');
  assert.equal(byId('settings-soundboard-mute-voice'), before, 'no repaint under the focused switch');
});

test('a switch that changes no row repaints the page when nothing is focused', async () => {
  renderView();
  const before = byId('settings-soundboard-mute-voice');
  await click('settings-soundboard-mute-voice', { focus: false });
  assert.notEqual(byId('settings-soundboard-mute-voice'), before, 'repainted with the saved value');
});

test('a switch outside the soundboard keeps the old rule: no repaint while focused', async () => {
  renderView();
  const before = byId('settings-show-text');
  assert.ok(before, 'the « show text » switch is painted');
  await click('settings-show-text');
  assert.equal(deviceSettings.showText, before.checked, 'the change is saved');
  assert.equal(byId('settings-show-text'), before, 'no repaint under the focused switch');
});

test('« Écouter dans le casque » changed without focus still shows its rows', async () => {
  deviceSettings = { ...deviceSettings, soundboard: { ...deviceSettings.soundboard, monitor: false } };
  await loadDeviceSettings();
  renderView();
  await click('settings-soundboard-monitor', { focus: false });
  assert.ok(byId('settings-soundboard-output'), 'the output row is shown');
  assert.equal(document.activeElement, null, 'no focus is invented');
});

test('leaving the settings before the save lands paints nothing', async () => {
  renderView();
  let release;
  holdSave = { promise: new Promise((resolve) => (release = resolve)) };
  const box = byId('settings-soundboard-monitor');
  box.focus();
  box.checked = !box.checked;
  const saving = Promise.all((box.listeners.change || []).map((handler) => handler({ target: box })));
  // The user goes to the board of a guild in the meantime.
  state.page = 'guild';
  state.activeGuildId = null;
  const painted = view.children[0];
  release();
  await saving;
  holdSave = null;
  assert.equal(view.children[0], painted, 'the view left is not repainted');
  state.page = 'settings';
});
