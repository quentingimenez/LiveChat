// Protects « Micro (soundboard) » of the settings page while a change of
// the component runs, and once it ends. The defect of 2026-12-11: during
// « Appliquer », the state read again (the window back to the front after
// the UAC prompt, the microphones changed by the audio restart) was
// unreadable, the list of microphones vanished and the page shrank to a
// third of its height. The list now stays in place, every box off, with
// the ticks the change started from, whatever the shell answers meanwhile;
// the section's one status line tells each step the shell reports
// (`overlay://mic-setup-progress`), then what the change did, in place of a
// toast while the page shows (a toast once it is left). The labels of the
// buttons stay as they are; the one of the change running is marked busy.
// A state that cannot be read is read again on demand, never by a change.
// A microphone Windows runs no effect on cannot
// be ticked and says why; one the component was never seen running on
// stays ticked, labelled, and « Réparer » checks it. One refused with no
// driver to tie the refusal to keeps its box, labelled, to be tried again.
// The state and the microphones share one row.
//
// The list as the user asked for it after the review of 2026-12-11: one
// microphone a line, a box each (no switch); the ones the component is on
// shown above, always; the others in a panel under them, folded until
// opened, open when none is on. Both follow the state applied, not the
// ticks: a tick moves nothing until « Appliquer ». While a change runs, the
// panel stays as open or folded as it was, its toggle off.
//
// views/mic-settings.js and the settings page run for real over
// helpers/fake-editor-dom.mjs; the shell answers `mic_setup_status` and
// holds `mic_setup_run` until the test ends it, and its events reach the
// listeners the page registered.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
after(() => dom.restore());
// The settings page measures its one-line descriptions (core/measure.js).
document.createRange = () => ({ selectNodeContents() {}, getBoundingClientRect: () => ({ width: 0 }) });

const HEADSET = '{0.0.1.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';
const STEAM = '{0.0.1.00000000}.{B561A736-4331-45AF-B205-C494DBB59FB1}';
const STEAM_NAME = 'Microphone (Steam Streaming Microphone)';

// What the PC reports: the component on `equipped`.
function micView({ equipped = [MV7], refused = [], unchecked = [], lost = [], retry = [] } = {}) {
  const device = (id, name, isDefault) => ({
    id,
    name,
    default: isDefault,
    equipped: equipped.includes(id),
    unchecked: unchecked.includes(id),
    lost: lost.includes(id),
    refused: refused.includes(id),
    retry: retry.includes(id),
    unplugged: false,
    disabled: false,
  });
  return {
    available: true,
    unavailableReason: null,
    bundledVersion: 2,
    installed: equipped.length + lost.length > 0,
    installedVersion: equipped.length + lost.length > 0 ? 2 : null,
    disabled: false,
    needsRepair: lost.length > 0,
    orphan: false,
    devices: [device(HEADSET, 'Casque (Arctis 7)', true), device(MV7, 'Shure MV7', false), device(STEAM, STEAM_NAME, false)],
    maxMicrophones: 4,
  };
}

// What the shell answers while the elevated helper runs: nothing of ours
// can be read.
const UNREADABLE = {
  available: false,
  unavailableReason: 'status_failed',
  devices: micView({ equipped: [] }).devices,
};

const shell = { view: micView(), running: false, runs: [], finish: null };

// The page's event listeners, as the shell holds them.
const callbacks = new Map();
const listeners = new Map();

window.__TAURI_INTERNALS__ = {
  transformCallback(callback) {
    const id = callbacks.size + 1;
    callbacks.set(id, callback);
    return id;
  },
  async invoke(command, args) {
    if (command === 'plugin:event|listen') {
      listeners.set(args.event, [...(listeners.get(args.event) || []), args.handler]);
      return 0;
    }
    if (command === 'mic_setup_status') {
      return shell.running ? UNREADABLE : shell.view;
    }
    if (command === 'mic_setup_run') {
      shell.runs.push(args.payload);
      shell.running = true;
      return new Promise((resolve) => {
        shell.finish = (answer) => {
          shell.running = false;
          if (answer && answer.view) {
            shell.view = answer.view;
          }
          resolve(answer);
        };
      });
    }
    if (command === 'shortcut_conflicts_get') {
      return [];
    }
    return {};
  },
};

// The shell sends `event` to the board.
function emit(event, payload) {
  for (const id of listeners.get(event) || []) {
    callbacks.get(id)({ event, payload });
  }
}

const { state } = await import('../../web/app/core/state.js');
const { MIC_SECTION_TITLE, MIC_TAG_DEFAULT, MIC_TAG_REFUSED, MIC_TAG_UNCHECKED, micSetupModel, progressText, runMessage } = await import(
  '../../web/app/core/mic-setup.js'
);
const { openSettings } = await import('../../web/app/views/settings.js');
const { selectGuild } = await import('../../web/app/views/rail.js');

for (const [tag, id] of [['nav', 'rail'], ['header', 'header']]) {
  const root = document.createElement(tag);
  root.setAttribute('id', id);
  document.body.append(root);
}
const viewRoot = document.createElement('main');
viewRoot.setAttribute('id', 'view');
document.body.append(viewRoot);
Object.getPrototypeOf(viewRoot).scrollIntoView = function scrollIntoView() {};

const settle = async () => {
  for (let index = 0; index < 8; index += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
};

const micSection = () =>
  viewRoot.querySelectorAll('.settings-section').find((node) => node.querySelector('.settings-title').textContent === MIC_SECTION_TITLE);
const boxes = () => micSection().querySelectorAll('[data-mic-device]');
const box = (id) => boxes().find((input) => input.dataset.micDevice === id);
const ticked = () => boxes().filter((input) => input.checked).map((input) => input.dataset.micDevice);
const apply = () => micSection().querySelector('[data-mic-apply]');
const statuses = () => micSection().querySelectorAll('[role="status"]');
const status = () => statuses()[0];
const rowLabels = () => micSection().querySelectorAll('.settings-label').map((node) => node.textContent.trim());
const buttonLabels = () => micSection().querySelectorAll('button').map((node) => node.textContent.trim());
const tags = (id) => box(id).parentElement.querySelectorAll('.settings-mic-tag').map((node) => node.textContent);
// The panel of the other microphones, its toggle, and the IDs on each side.
const toggle = () => micSection().querySelector('.settings-mic-more');
const panel = () => micSection().querySelector(`#${toggle().getAttribute('aria-controls')}`);
const ids = (node) => node.querySelectorAll('[data-mic-device]').map((input) => input.dataset.micDevice);
const inPanel = () => (toggle() ? ids(panel()) : []);
const shownAbove = () => boxes().map((input) => input.dataset.micDevice).filter((id) => !inPanel().includes(id));
const folded = () => [toggle().getAttribute('aria-expanded'), panel().hidden];
const FOLDED = ['false', true];
const OPEN = ['true', false];

function tick(id, checked) {
  const input = box(id);
  input.checked = checked;
  input.dispatchEvent(new Event('change', { bubbles: true }));
}

async function open() {
  openSettings();
  await settle();
}

// Ticks the headset beside the MV7 and starts « Appliquer ».
async function applyHeadset() {
  await open();
  tick(HEADSET, true);
  apply().click();
  await settle();
}

beforeEach(async () => {
  if (shell.finish && shell.running) {
    shell.finish({ ok: false, reason: 'cancelled', view: shell.view });
    await settle();
  }
  shell.view = micView();
  shell.running = false;
  shell.runs.length = 0;
  shell.finish = null;
});

test('the list stays in place, off, with the ticks the change started from, while the state read meanwhile is unreadable', async () => {
  await open();
  tick(HEADSET, true);
  const listed = boxes().map((input) => input.dataset.micDevice);
  const rows = rowLabels();
  const buttons = buttonLabels();
  apply().click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'install', endpoints: [HEADSET, MV7] }]);
  // The audio restart changes the microphones, the UAC prompt gives the
  // window back the focus: both read the state again, unreadable now.
  emit('overlay://mic-devices-changed', null);
  window.dispatch('focus');
  await settle();
  assert.deepEqual(
    boxes().map((input) => input.dataset.micDevice),
    listed,
    'the list changed during the run',
  );
  // The MV7 above, the headset still in the panel: nothing moves before the answer.
  assert.deepEqual(ticked(), [MV7, HEADSET], 'the ticks the change started from');
  assert.ok(
    boxes().every((input) => input.disabled),
    'a box can be ticked during the run',
  );
  assert.equal(apply().disabled, true);
  assert.deepEqual(rowLabels(), rows, 'the rows of the section changed during the run');
  assert.deepEqual(buttonLabels(), buttons, 'a button changed its label during the run');
  assert.notEqual(status().textContent, micSetupModel(UNREADABLE).status, 'the unreadable state is shown');
  // The answer brings the state of the PC.
  shell.finish({ ok: true, reason: null, view: micView({ equipped: [HEADSET, MV7] }) });
  await settle();
  assert.deepEqual(ticked(), [HEADSET, MV7]);
  assert.ok(boxes().every((input) => !input.disabled));
  assert.equal(apply().disabled, true, 'nothing left to apply');
});

test('the one status line tells each step the shell reports, then what the change did, without a toast', async () => {
  await open();
  const idle = status().textContent;
  const before = shell.view;
  tick(HEADSET, true);
  apply().click();
  await settle();
  const steps = [status().textContent];
  assert.equal(status().getAttribute('aria-busy'), 'true');
  for (const phase of ['applying', 'checking']) {
    emit('overlay://mic-setup-progress', { phase });
    await settle();
    assert.equal(statuses().length, 1, 'one status line');
    steps.push(status().textContent);
  }
  assert.deepEqual(
    steps,
    ['consent', 'applying', 'checking'].map((phase) => progressText('install', phase)),
  );
  assert.equal(new Set([...steps, idle]).size, 4, 'two steps, or a step and the state, read alike');
  const answer = { ok: true, reason: null, view: micView({ equipped: [HEADSET, MV7] }) };
  shell.finish(answer);
  await settle();
  assert.equal(status().textContent, runMessage('install', answer, before).text);
  assert.equal(status().dataset.tone, 'done');
  assert.equal(status().getAttribute('aria-busy'), null);
  assert.deepEqual(dom.toasts(), [], 'a toast while the page shows the result');
  // A step told with no change running is someone else's.
  emit('overlay://mic-setup-progress', { phase: 'checking' });
  await settle();
  assert.equal(status().textContent, runMessage('install', answer, before).text);
  // The next tick brings the state back.
  tick(MV7, false);
  assert.equal(status().textContent, micSetupModel(shell.view, [HEADSET]).status);
});

test('a change that ends once the page is left says so in a toast, and the page opens on the state', async () => {
  await applyHeadset();
  await selectGuild(null);
  assert.notEqual(state.page, 'settings');
  const answer = { ok: true, reason: null, view: micView({ equipped: [HEADSET, MV7] }) };
  shell.finish(answer);
  await settle();
  assert.deepEqual(
    dom.toasts().map((toast) => toast.message),
    [runMessage('install', answer, micView()).text],
  );
  await open();
  assert.equal(status().textContent, micSetupModel(shell.view).status);
});

test('a failed change says why on the status line and keeps the ticks to try again', async () => {
  await applyHeadset();
  const answer = { ok: false, reason: 'cancelled', view: micView() };
  shell.finish(answer);
  await settle();
  assert.equal(status().textContent, runMessage('install', answer).text);
  assert.equal(status().dataset.tone, 'error');
  assert.deepEqual(ticked(), [MV7, HEADSET]);
  assert.equal(apply().disabled, false);
  assert.ok(boxes().filter((input) => input.dataset.micDevice !== STEAM).every((input) => !input.disabled));
});

test('a change answered without a state reads it again', async () => {
  await applyHeadset();
  shell.view = micView({ equipped: [HEADSET, MV7] });
  shell.finish({ ok: true, reason: null });
  await settle();
  assert.deepEqual(ticked(), [HEADSET, MV7], 'the state of the PC was not read again');
});

test('a microphone Windows runs no effect on cannot be ticked and says why', async () => {
  shell.view = micView({ refused: [STEAM] });
  await open();
  assert.equal(box(STEAM).disabled, true);
  assert.equal(box(STEAM).checked, false);
  assert.deepEqual(tags(STEAM), [MIC_TAG_REFUSED]);
  assert.ok(box(STEAM).parentElement.textContent.includes(STEAM_NAME), 'its name is not shown');
  assert.ok(inPanel().includes(STEAM), 'it is not with the other microphones');
  assert.deepEqual(tags(MV7), []);
  assert.deepEqual(tags(HEADSET), [MIC_TAG_DEFAULT], 'the default microphone is not marked');
});

test('an installation Windows refuses on a microphone says so, and the list shows it refused', async () => {
  await open();
  tick(STEAM, true);
  apply().click();
  await settle();
  shell.finish({ ok: true, reason: null, view: micView({ refused: [STEAM] }) });
  await settle();
  assert.ok(status().textContent.includes(STEAM_NAME), status().textContent);
  assert.equal(box(STEAM).disabled, true);
  assert.deepEqual(ticked(), [MV7]);
  assert.deepEqual(shownAbove(), [MV7]);
  assert.deepEqual(inPanel(), [HEADSET, STEAM], 'the refused microphone left the panel');
});

test('a microphone the component was never seen running on stays ticked, labelled', async () => {
  shell.view = micView({ unchecked: [MV7] });
  await open();
  assert.deepEqual(ticked(), [MV7]);
  assert.equal(box(MV7).disabled, false);
  assert.deepEqual(tags(MV7), [MIC_TAG_UNCHECKED]);
});

test('the state and the microphones share one row', async () => {
  await open();
  const rows = micSection().querySelectorAll('.settings-row');
  const withStatus = rows.filter((row) => row.querySelectorAll('[role="status"]').length > 0);
  assert.equal(withStatus.length, 1);
  assert.equal(withStatus[0].querySelectorAll('[data-mic-device]').length, boxes().length, 'the list is on another row');
  assert.equal(withStatus[0].querySelectorAll('[data-mic-apply]').length, 1, '« Appliquer » is on another row');
  assert.equal(
    rows.filter((row) => row.querySelectorAll('[data-mic-device]').length > 0).length,
    1,
    'the microphones are split over rows',
  );
});

const busy = () =>
  micSection()
    .querySelectorAll('button')
    .filter((node) => node.getAttribute('aria-busy') === 'true')
    .map((node) => node.textContent.trim());
const lists = () => micSection().querySelectorAll('.settings-mic-list');
const listsOff = () => lists().map((node) => node.getAttribute('aria-disabled'));
const button = (action) => {
  const label = micSetupModel(shell.view).actions.find((item) => item.action === action).label;
  return micSection().querySelectorAll('button').find((node) => node.textContent.trim() === label);
};

test('the button of the change running is the one marked busy, and the list is marked off', async () => {
  await open();
  assert.deepEqual(busy(), [], 'a button is busy at rest');
  assert.deepEqual(listsOff(), [null, null]);
  button('disable').click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'disable' }]);
  assert.deepEqual(busy(), [button('disable').textContent.trim()]);
  assert.deepEqual(listsOff(), ['true', 'true'], 'a list is not marked off');
  shell.finish({ ok: false, reason: 'cancelled', view: micView() });
  await settle();
  assert.deepEqual(busy(), []);
  assert.deepEqual(listsOff(), [null, null]);
  tick(HEADSET, true);
  apply().click();
  await settle();
  assert.deepEqual(busy(), [apply().textContent.trim()]);
});

test('« Réparer » checks a microphone never seen running', async () => {
  shell.view = micView({ unchecked: [MV7] });
  await open();
  assert.ok(status().textContent.includes('« Réparer »'), status().textContent);
  button('repair').click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'repair' }]);
});

test('a microphone refused with no driver to tie that to keeps its box, labelled, and ticking it tries it again', async () => {
  shell.view = micView({ retry: [STEAM] });
  await open();
  assert.equal(box(STEAM).disabled, false);
  assert.deepEqual(tags(STEAM), [MIC_TAG_REFUSED]);
  assert.ok(!box(STEAM).parentElement.className.split(' ').includes('is-refused'), 'drawn as a box that cannot be ticked');
  assert.ok(inPanel().includes(STEAM));
  tick(STEAM, true);
  apply().click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'install', endpoints: [MV7, STEAM] }]);
});

test('a step the shell does not name leaves the status line as it is', async () => {
  await applyHeadset();
  emit('overlay://mic-setup-progress', { phase: 'checking' });
  await settle();
  const step = status().textContent;
  for (const payload of [{}, { phase: 2 }, null]) {
    emit('overlay://mic-setup-progress', payload);
    await settle();
    assert.equal(status().textContent, step, JSON.stringify(payload));
  }
});

test('a state that cannot be read shows no list, and is read again on demand without a change', async () => {
  shell.view = UNREADABLE;
  await open();
  assert.equal(statuses().length, 1);
  assert.equal(status().textContent, micSetupModel(UNREADABLE).status);
  assert.equal(boxes().length, 0);
  assert.equal(apply(), null);
  const retry = button('refresh');
  shell.view = micView();
  retry.click();
  await settle();
  assert.deepEqual(shell.runs, [], 'reading again ran a change');
  assert.deepEqual(ticked(), [MV7], 'the state was not read again');
});

test('each microphone is a box with its name and its tags together, a refused one marked', async () => {
  shell.view = micView({ refused: [STEAM] });
  await open();
  const names = new Map(shell.view.devices.map((device) => [device.id, device.name]));
  assert.equal(boxes().length, names.size);
  for (const input of boxes()) {
    const label = input.parentElement;
    const classes = label.className.split(' ');
    assert.equal(input.getAttribute('type'), 'checkbox');
    assert.equal(input.closest('.switch'), null, 'drawn as a switch');
    assert.ok(classes.includes('settings-mic-device'), 'not laid out one a line');
    assert.equal(classes.includes('is-refused'), input.dataset.micDevice === STEAM, input.dataset.micDevice);
    const text = label.querySelector('.settings-mic-text');
    assert.equal(text.querySelector('.settings-mic-name').textContent, names.get(input.dataset.micDevice));
    assert.equal(
      text.querySelectorAll('.settings-mic-tag').length,
      label.querySelectorAll('.settings-mic-tag').length,
      'a tag is away from the name',
    );
  }
  assert.ok(status().className.split(' ').includes('settings-mic-status'));
  // One frame holds both lists; the toggle and its panel go together, under
  // the list above; the toggle is a plain button with its chevron.
  const frames = micSection().querySelectorAll('.settings-mic-devices');
  assert.equal(frames.length, 1);
  assert.equal(frames[0].querySelectorAll('[data-mic-device]').length, boxes().length);
  assert.equal(toggle().parentElement, panel().parentElement);
  assert.ok(toggle().parentElement.classList.contains('settings-mic-others'));
  assert.equal(toggle().getAttribute('type'), 'button');
  assert.ok(toggle().querySelector('path').getAttribute('d'), 'the toggle has no chevron');
});

test('only the microphones the component is on are shown above the others, ticked, with their tags', async () => {
  shell.view = micView({ equipped: [MV7], unchecked: [MV7] });
  await open();
  assert.deepEqual(shownAbove(), [MV7]);
  assert.deepEqual(inPanel(), [HEADSET, STEAM]);
  assert.deepEqual(ticked(), [MV7], 'a microphone above is not ticked, or one of the panel is');
  assert.deepEqual(tags(MV7), [MIC_TAG_UNCHECKED]);
  assert.equal(toggle().textContent.trim(), 'Autres micros (2)');
  // Two equipped, the default one with its tag; one Windows took it from,
  // still meant to be on it.
  shell.view = micView({ equipped: [HEADSET, MV7] });
  await open();
  assert.deepEqual(shownAbove(), [HEADSET, MV7]);
  assert.deepEqual(tags(HEADSET), [MIC_TAG_DEFAULT]);
  assert.equal(toggle().textContent.trim(), 'Autres micros (1)');
  shell.view = micView({ equipped: [], lost: [MV7] });
  await open();
  assert.deepEqual(shownAbove(), [MV7]);
  assert.deepEqual(ticked(), [MV7]);
  // Every microphone equipped: no panel.
  shell.view = micView({ equipped: [HEADSET, MV7, STEAM] });
  await open();
  assert.equal(toggle(), null);
  assert.deepEqual(shownAbove(), [HEADSET, MV7, STEAM]);
  // None equipped: every one in the panel, none above.
  shell.view = micView({ equipped: [] });
  await open();
  assert.deepEqual(shownAbove(), []);
  assert.deepEqual(inPanel(), [HEADSET, MV7, STEAM]);
  assert.equal(lists().length, 1, 'an empty list above');
});

test('the panel starts folded, open when no microphone is equipped, and opens and folds on demand', async () => {
  await open();
  assert.deepEqual(folded(), FOLDED);
  assert.equal(toggle().disabled, false);
  toggle().click();
  await settle();
  assert.deepEqual(folded(), OPEN);
  assert.equal(document.activeElement, toggle(), 'the toggle lost the focus');
  toggle().click();
  await settle();
  assert.deepEqual(folded(), FOLDED);
  // Opened, then the page left and opened again: folded again.
  toggle().click();
  await selectGuild(null);
  await open();
  assert.deepEqual(folded(), FOLDED, 'the panel stayed open from the last visit');
  shell.view = micView({ equipped: [] });
  await open();
  assert.deepEqual(folded(), OPEN);
  toggle().click();
  await settle();
  assert.deepEqual(folded(), FOLDED);
});

test('a tick moves no microphone until « Appliquer », then the lists follow the PC', async () => {
  await open();
  toggle().click();
  await settle();
  tick(HEADSET, true);
  tick(MV7, false);
  assert.deepEqual(shownAbove(), [MV7], 'an untick moved the MV7');
  assert.deepEqual(inPanel(), [HEADSET, STEAM], 'a tick moved the headset');
  assert.equal(box(HEADSET).checked, true);
  assert.equal(box(MV7).checked, false);
  assert.deepEqual(folded(), OPEN);
  apply().click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'install', endpoints: [HEADSET] }]);
  assert.deepEqual(shownAbove(), [MV7], 'a microphone moved during the run');
  assert.deepEqual(inPanel(), [HEADSET, STEAM]);
  shell.finish({ ok: true, reason: null, view: micView({ equipped: [HEADSET] }) });
  await settle();
  assert.deepEqual(shownAbove(), [HEADSET]);
  assert.deepEqual(inPanel(), [MV7, STEAM]);
  assert.deepEqual(ticked(), [HEADSET]);
});

test('while a change runs the panel stays as open or folded as it was, its toggle off', async () => {
  for (const opened of [false, true]) {
    await open();
    if (opened) {
      toggle().click();
      await settle();
    }
    const before = folded();
    assert.deepEqual(before, opened ? OPEN : FOLDED);
    tick(MV7, false);
    apply().click();
    await settle();
    assert.deepEqual(shell.runs.at(-1), { action: 'uninstall' });
    emit('overlay://mic-devices-changed', null);
    window.dispatch('focus');
    emit('overlay://mic-setup-progress', { phase: 'checking' });
    await settle();
    assert.deepEqual(folded(), before, 'the panel opened or folded during the run');
    assert.equal(toggle().disabled, true, 'the panel can be opened or folded during the run');
    shell.finish({ ok: false, reason: 'cancelled', view: micView() });
    await settle();
    assert.deepEqual(folded(), before);
    assert.equal(toggle().disabled, false);
  }
});

test('once a microphone is applied from none, the others fold, unless the panel was opened by hand', async () => {
  for (const byHand of [false, true]) {
    shell.view = micView({ equipped: [] });
    await open();
    if (byHand) {
      toggle().click();
      await settle();
      toggle().click();
      await settle();
    }
    assert.deepEqual(folded(), OPEN);
    tick(MV7, true);
    apply().click();
    await settle();
    // The view the run started from: open still, whatever is read meanwhile.
    emit('overlay://mic-devices-changed', null);
    await settle();
    assert.deepEqual(folded(), OPEN, 'the panel folded during the run');
    shell.finish({ ok: true, reason: null, view: micView({ equipped: [MV7] }) });
    await settle();
    assert.deepEqual(shownAbove(), [MV7]);
    assert.deepEqual(folded(), byHand ? OPEN : FOLDED, byHand ? 'the panel opened by hand folded' : 'the panel stayed open');
  }
});
