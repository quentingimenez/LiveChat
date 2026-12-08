// Protects the microphone picked in « Micro (soundboard) » of the settings
// page. Picking another microphone without applying it offers « Déplacer sur
// ce micro »; picking back the one the component is on takes the offer away.
// A pick left unapplied must not outlive the page: once the settings are left
// and opened again, the field shows the microphone the component is on, with
// no « Déplacer » offer. The page used to keep the old pick across visits.
//
// views/mic-settings.js and the settings page run for real over
// helpers/fake-editor-dom.mjs; the shell answers `mic_setup_status`.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
after(() => dom.restore());
// The settings page measures its one-line descriptions (core/measure.js).
document.createRange = () => ({ selectNodeContents() {}, getBoundingClientRect: () => ({ width: 0 }) });

const HEADSET = '{0.0.1.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';

// The component is on the MV7 (the registry keeps the GUID in lower case).
const micView = {
  available: true,
  unavailableReason: null,
  bundledVersion: 1,
  installed: true,
  installedVersion: 1,
  endpoint: MV7.toLowerCase(),
  endpointName: 'Shure MV7',
  disabled: false,
  needsRepair: false,
  orphan: false,
  devices: [
    { id: HEADSET, name: 'Casque (Arctis 7)', default: true },
    { id: MV7, name: 'Shure MV7', default: false },
  ],
};

window.__TAURI_INTERNALS__ = {
  transformCallback: () => 0,
  async invoke(command) {
    if (command === 'mic_setup_status') {
      return JSON.parse(JSON.stringify(micView));
    }
    if (command === 'shortcut_conflicts_get') {
      return [];
    }
    // Any other status: an empty answer, read once.
    return {};
  },
};

const { state } = await import('../../web/app/core/state.js');
const { openSettings } = await import('../../web/app/views/settings.js');
const { selectGuild } = await import('../../web/app/views/rail.js');

// The window's roots: the guild rail, the header and the view.
for (const [tag, id] of [['nav', 'rail'], ['header', 'header']]) {
  const root = document.createElement(tag);
  root.setAttribute('id', id);
  document.body.append(root);
}
const viewRoot = document.createElement('main');
viewRoot.setAttribute('id', 'view');
document.body.append(viewRoot);

const settle = async () => {
  for (let index = 0; index < 5; index += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
};

const field = () => viewRoot.querySelector('#settings-mic-device');
const actions = () => viewRoot.querySelectorAll('[data-mic-action]').map((button) => button.dataset.micAction);

// Picks a microphone the way the list does: a new value, then `change`.
function pick(id) {
  const select = field();
  assert.ok(select, 'the microphone list is not painted');
  select.value = id;
  select.dispatchEvent(new Event('change', { bubbles: true }));
}

async function open() {
  openSettings();
  await settle();
}

beforeEach(async () => {
  await open();
  pick(MV7);
});

test('the list starts on the microphone the component is on, with no move offered', async () => {
  assert.equal(field().value, MV7);
  assert.deepEqual(actions(), ['disable', 'uninstall']);
});

test('another microphone offers the move; picking back the active one takes it away', () => {
  pick(HEADSET);
  assert.equal(field().value, HEADSET);
  assert.ok(actions().includes('install'), '« Déplacer sur ce micro » is not offered');
  pick(MV7);
  assert.equal(field().value, MV7);
  assert.ok(!actions().includes('install'), '« Déplacer sur ce micro » stays on the active microphone');
});

test('leaving the settings drops a pick left unapplied', async () => {
  pick(HEADSET);
  await selectGuild(null);
  assert.notEqual(state.page, 'settings', 'the settings page was not left');
  await open();
  assert.equal(field().value, MV7, 'the field still shows the microphone picked before leaving');
  assert.ok(!actions().includes('install'), '« Déplacer sur ce micro » survives the visit');
});

test('opening the settings again from the settings button drops the pick too', async () => {
  pick(HEADSET);
  await open();
  assert.equal(field().value, MV7);
  assert.ok(!actions().includes('install'));
});
