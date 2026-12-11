// Protects the microphones ticked in « Micro (soundboard) » of the settings
// page. The boxes start on the microphones the component is on;
// « Appliquer » is offered exactly when the ticks differ from them, and
// sends one run for all of them (the component on the ticked ones, or
// taken off every microphone when none is ticked), after which the boxes
// follow what the PC reports, as after any other change done. Ticks left
// unapplied must not outlive the page: once the settings are left and
// opened again, the boxes show the microphones the component is on. Once
// as many boxes are ticked as the helper accepts, the others are off, with
// a short hint; a microphone disabled in Windows says so. The list's row
// does not repeat the section's title. The equipped microphones and the
// others form two groups, each named.
// « Régler » of the Soundboard tab opens the page on this section
// (`openSettingsAt`), even when the page still loads its settings.
//
// views/mic-settings.js and the settings page run for real over
// helpers/fake-editor-dom.mjs; the shell answers `mic_setup_status` and
// `mic_setup_run`.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
after(() => dom.restore());
// The settings page measures its one-line descriptions (core/measure.js).
document.createRange = () => ({ selectNodeContents() {}, getBoundingClientRect: () => ({ width: 0 }) });

const HEADSET = '{0.0.1.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';
const CAM = '{0.0.1.00000000}.{CCCCCCCC-1111-2222-3333-444444444444}';

// What the PC reports: the component on the MV7 at first.
function micView(equipped = [MV7]) {
  return {
    available: true,
    unavailableReason: null,
    bundledVersion: 1,
    installed: equipped.length > 0,
    installedVersion: equipped.length > 0 ? 1 : null,
    disabled: false,
    needsRepair: false,
    orphan: false,
    devices: [
      { id: HEADSET, name: 'Casque (Arctis 7)', default: true, equipped: equipped.includes(HEADSET), lost: false, unplugged: false, disabled: false },
      { id: MV7, name: 'Shure MV7', default: false, equipped: equipped.includes(MV7), lost: false, unplugged: false, disabled: false },
      { id: CAM, name: 'Webcam', default: false, equipped: equipped.includes(CAM), lost: false, unplugged: false, disabled: equipped.includes(CAM) },
    ],
    maxMicrophones: shell.max,
  };
}

const shell = { equipped: [MV7], runs: [], settingsDelay: null, max: 4 };

window.__TAURI_INTERNALS__ = {
  transformCallback: () => 0,
  async invoke(command, args) {
    if (command === 'mic_setup_status') {
      return micView(shell.equipped);
    }
    if (command === 'mic_setup_run') {
      const payload = args.payload;
      shell.runs.push(payload);
      if (payload.action === 'install') {
        shell.equipped = [...payload.endpoints];
      } else if (payload.action === 'uninstall') {
        shell.equipped = [];
      }
      return { ok: true, reason: null, view: micView(shell.equipped) };
    }
    if (command === 'shortcut_conflicts_get') {
      return [];
    }
    if (command === 'settings_get' && shell.settingsDelay) {
      await shell.settingsDelay;
    }
    // Any other status: an empty answer, read once.
    return {};
  },
};

const { state } = await import('../../web/app/core/state.js');
const { MIC_SECTION_TITLE } = await import('../../web/app/core/mic-setup.js');
const { openSettings, openSettingsAt } = await import('../../web/app/views/settings.js');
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

// Every section the page scrolled to.
const scrolled = [];
Object.getPrototypeOf(viewRoot).scrollIntoView = function scrollIntoView() {
  scrolled.push(this);
};

const settle = async () => {
  for (let index = 0; index < 5; index += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
};

const boxes = () => viewRoot.querySelectorAll('[data-mic-device]');
const box = (id) => boxes().find((input) => input.dataset.micDevice === id);
const ticked = () => boxes().filter((input) => input.checked).map((input) => input.dataset.micDevice);
const apply = () => viewRoot.querySelector('[data-mic-apply]');

// Ticks or unticks a box the way a click does: a new state, then `change`.
function tick(id, checked) {
  const input = box(id);
  assert.ok(input, `no box for ${id}`);
  input.checked = checked;
  input.dispatchEvent(new Event('change', { bubbles: true }));
}

async function open() {
  openSettings();
  await settle();
}

beforeEach(async () => {
  shell.equipped = [MV7];
  shell.max = 4;
  shell.runs.length = 0;
  shell.settingsDelay = null;
  scrolled.length = 0;
});

const micLink = () => document.querySelectorAll('.settings-nav-link').find((link) => link.textContent === MIC_SECTION_TITLE);
const isMicSection = (node) => node.querySelector('.settings-title').textContent === MIC_SECTION_TITLE;
const micSection = () => viewRoot.querySelectorAll('.settings-section').find(isMicSection);

// First: the page has never read its settings yet.
test('a page still loading its settings goes to the section once it is painted', async () => {
  let release;
  shell.settingsDelay = new Promise((resolve) => {
    release = resolve;
  });
  openSettingsAt(MIC_SECTION_TITLE);
  await settle();
  assert.equal(micSection(), undefined, 'the page is not loading');
  release();
  await settle();
  assert.equal(micLink().getAttribute('aria-current'), 'true');
  assert.ok(scrolled.some(isMicSection), 'the page did not scroll to the section');
});

test('the boxes start on the microphones the component is on, with nothing to apply', async () => {
  await open();
  // The MV7 above, the others in the panel under it.
  assert.deepEqual(boxes().map((input) => input.dataset.micDevice), [MV7, HEADSET, CAM]);
  assert.deepEqual(ticked(), [MV7]);
  assert.equal(apply().disabled, true);
});

test('a tick offers « Appliquer », ticking back the PC state takes it away', async () => {
  await open();
  tick(HEADSET, true);
  assert.deepEqual(ticked(), [MV7, HEADSET]);
  assert.equal(apply().disabled, false);
  tick(HEADSET, false);
  assert.deepEqual(ticked(), [MV7]);
  assert.equal(apply().disabled, true);
});

test('« Appliquer » sends one run for every ticked microphone, then the boxes follow the PC', async () => {
  await open();
  tick(HEADSET, true);
  apply().click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'install', endpoints: [HEADSET, MV7] }]);
  assert.deepEqual(ticked(), [HEADSET, MV7]);
  assert.equal(apply().disabled, true, 'nothing left to apply');
});

test('unticking every microphone takes the component off them all', async () => {
  await open();
  tick(MV7, false);
  assert.deepEqual(ticked(), []);
  apply().click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'uninstall' }]);
  assert.deepEqual(ticked(), []);
});

test('any change done drops the ticks left unapplied: the boxes show the PC again', async () => {
  await open();
  tick(HEADSET, true);
  viewRoot.querySelector('[data-mic-action="disable"]').click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'disable' }]);
  assert.deepEqual(ticked(), [MV7]);
  assert.equal(apply().disabled, true);
});

test('leaving the settings drops ticks left unapplied', async () => {
  await open();
  tick(HEADSET, true);
  await selectGuild(null);
  assert.notEqual(state.page, 'settings', 'the settings page was not left');
  await open();
  assert.deepEqual(ticked(), [MV7], 'the boxes still show the ticks made before leaving');
  assert.equal(apply().disabled, true);
});

test('opening the settings again from the settings button drops the ticks too', async () => {
  await open();
  tick(HEADSET, true);
  await open();
  assert.deepEqual(ticked(), [MV7]);
  assert.equal(apply().disabled, true);
});

test('« Régler » of the Soundboard tab opens the page on the microphone section', async () => {
  await selectGuild(null);
  openSettingsAt(MIC_SECTION_TITLE);
  await settle();
  assert.equal(state.page, 'settings');
  assert.equal(micLink().getAttribute('aria-current'), 'true', 'the section is not the current one');
  assert.ok(scrolled.some(isMicSection), 'the page did not scroll to the section');
});

test('once the last box the helper accepts is ticked, the others are off with a hint', async () => {
  shell.max = 2;
  await open();
  const limitHint = () => micSection().querySelectorAll('.settings-hint').find((node) => node.textContent === '2 micros au plus.');
  assert.equal(limitHint(), undefined, 'a hint below the limit');
  tick(HEADSET, true);
  assert.deepEqual(ticked(), [MV7, HEADSET]);
  assert.equal(box(CAM).disabled, true, 'a third box can be ticked');
  assert.equal(box(HEADSET).disabled, false, 'a ticked box can no longer be unticked');
  assert.ok(limitHint(), 'the limit is not said');
  tick(HEADSET, false);
  assert.equal(box(CAM).disabled, false);
  assert.equal(limitHint(), undefined);
});

test('a microphone disabled in Windows says so, not « débranché »', async () => {
  shell.equipped = [CAM];
  await open();
  const label = box(CAM).parentElement;
  assert.ok(label.textContent.includes('désactivé dans Windows'), label.textContent);
  assert.ok(!label.textContent.includes('débranché'), label.textContent);
  // Shown as a tag beside the name, as « débranché » and « à réparer ».
  const tag = label.querySelector('.settings-mic-tag');
  assert.equal(tag && tag.textContent, 'désactivé dans Windows');
});

test('the boxes form two groups named for what they hold, in a labelled row', async () => {
  await open();
  const groups = micSection().querySelectorAll('.settings-mic-list');
  assert.deepEqual(
    groups.map((node) => [node.getAttribute('role'), node.getAttribute('aria-label'), node.querySelectorAll('[data-mic-device]').length]),
    [
      ['group', 'Micros équipés', 1],
      ['group', 'Autres micros', 2],
    ],
  );
  const row = micSection()
    .querySelectorAll('.settings-row')
    .find((node) => node.querySelectorAll('[data-mic-device]').length > 0);
  const label = row.querySelector('.settings-label').textContent.trim();
  assert.ok(label.length > 0, 'the row has no label');
  assert.notEqual(label, 'Micros', 'the row repeats the section title');
});

test('the list of microphones does not repeat the section title', async () => {
  await open();
  const rowLabels = micSection()
    .querySelectorAll('.settings-label')
    .map((node) => node.textContent.trim());
  assert.ok(!rowLabels.includes('Micros'), rowLabels.join(' | '));
});
