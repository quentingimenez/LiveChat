// The level meter of the settings opens the microphone only once its panel is
// on the page: never on « Chargement des paramètres… » nor on « Paramètres
// indisponibles » (the settings could not be read, no meter is shown), and
// on the paint that brings the « Soundboard » section in. Its own file: the
// settings stay loaded once read, so the pages before that need a fresh
// process.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { installFakeSettingsDom } from './helpers/fake-settings-dom.mjs';

// The pending `settings_get`, settled by the test.
let pending = null;
const commands = [];

const { view, byId } = installFakeSettingsDom(async (command) => {
  if (command === 'plugin:event|listen') {
    return 0;
  }
  if (command === 'settings_get') {
    return new Promise((resolve, reject) => {
      pending = { resolve, reject };
    });
  }
  commands.push(command);
  switch (command) {
    case 'soundboard_outputs_get':
      return { outputs: [] };
    case 'mic_setup_status':
      return {
        available: true,
        installed: true,
        disabled: false,
        devices: [{ id: 'mic', name: 'Micro', default: false, equipped: true, lost: false, unplugged: false }],
        voiceEndpoint: 'mic',
      };
    case 'soundboard_levels_get':
      return { running: true, voiceDb: null, soundDb: null, voiceLufs: null, micGainDb: 0 };
    case 'soundboard_meter_start':
      return { voice: 'ok' };
    case 'shortcut_conflicts_get':
      return [];
    default:
      return {};
  }
});

const { state } = await import('../../web/app/core/state.js');
const { renderView } = await import('../../web/app/views/view.js');
const { loadDeviceSettings } = await import('../../web/app/views/settings.js');

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const count = (name) => commands.filter((one) => one === name).length;

function textOf(node) {
  if (!node || typeof node !== 'object') {
    return '';
  }
  return [node.textContent, ...(node.children || []).map(textOf)].join('');
}

test('no meter while the settings load nor when they cannot be read, one start once the section shows', async () => {
  state.page = 'settings';
  const first = loadDeviceSettings();
  await wait(60);
  assert.match(textOf(view), /Chargement des paramètres/);
  assert.equal(count('soundboard_meter_start'), 0, 'the microphone opens on the loading page');

  pending.reject('settings_failed');
  await first;
  await wait(60);
  assert.match(textOf(view), /Paramètres indisponibles/);
  renderView();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 0, 'the microphone opens on the error page');
  assert.equal(count('soundboard_levels_get'), 0, 'polling without a meter shown');

  const second = loadDeviceSettings();
  await wait(10);
  pending.resolve({ soundboard: { monitor: false, micMode: 'voice' } });
  await second;
  await wait(60);
  assert.ok(byId('settings-soundboard-meter-note'), 'the meter is not shown once the settings are read');
  assert.equal(count('soundboard_meter_start'), 1, 'the meter does not start once its section shows');
  renderView();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 1);
});
