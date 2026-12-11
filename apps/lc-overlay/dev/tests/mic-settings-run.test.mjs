// Protects « Micro (soundboard) » of the settings page while a change of
// the component runs, and once it ends. The defect of 2026-12-11: during
// « Appliquer », the state read again (the window back to the front after
// the UAC prompt, the microphones changed by the audio restart) was
// unreadable, the list of microphones vanished and the page shrank to a
// third of its height. The list now stays in place, every box off, with
// the ticks the change started from, whatever the shell answers meanwhile;
// beside the button clicked, each step the shell reports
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
// opened. Both follow the state applied, not the ticks: a tick moves
// nothing until « Appliquer ». While a change runs, the panel stays as
// open or folded as it was, its toggle off. Since the second review of
// 2026-12-11: with none equipped, every microphone in one list, no panel;
// the line of what is wrong, above the list, hidden while nothing is; a
// second click during a change starts nothing; a microphone ticked again
// that Windows still refuses is told. As the user chose then: a change
// tells its steps and its outcome beside the button clicked, « Appliquer »
// or the component's ones, in a room kept from the start; what its check
// found goes with what is wrong. Since the third review of 2026-12-11:
// nothing moves while a change runs, what was said above the list
// included; once it ends, only its new state can change the page.
//
// views/mic-settings.js and the settings page run for real over
// helpers/fake-editor-dom.mjs; the shell answers `mic_setup_status` and
// holds `mic_setup_run` until the test ends it, and its events reach the
// listeners the page registered.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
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
function micView({ equipped = [MV7], refused = [], unchecked = [], lost = [], retry = [], silent = [] } = {}) {
  const device = (id, name, isDefault) => ({
    id,
    name,
    default: isDefault,
    equipped: equipped.includes(id),
    unchecked: unchecked.includes(id),
    lost: lost.includes(id),
    refused: refused.includes(id),
    retry: retry.includes(id),
    silent: silent.includes(id),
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

const shell = { view: micView(), running: false, runs: [], finish: null, fail: null };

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
      return new Promise((resolve, reject) => {
        shell.finish = (answer) => {
          shell.running = false;
          if (answer && answer.view) {
            shell.view = answer.view;
          }
          resolve(answer);
        };
        // The shell could not run it at all.
        shell.fail = (error) => {
          shell.running = false;
          reject(error);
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
const { MIC_RESTART_WARNING, MIC_SECTION_TITLE, MIC_TAG_DEFAULT, MIC_TAG_REFUSED, MIC_TAG_UNCHECKED, micSetupModel, progressText, runMessage } = await import(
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
// What is wrong, above the list.
const problems = () => micSection().querySelector('.settings-mic-status');
// Beside « Appliquer » (`apply`) or the component's buttons (`component`):
// what a change started there does, then what it did.
const feedback = (from) => micSection().querySelectorAll('.settings-mic-feedback').find((node) => node.dataset.for === from);
// The section as drawn, the text beside the buttons aside: its elements,
// their classes, what is hidden, every other text. The same skeleton takes
// the same room.
function skeleton(node = micSection()) {
  const own = `${node.tagName}.${node.className}${node.hidden ? '[hidden]' : ''}`;
  if (node.classList.contains('settings-mic-feedback')) {
    return own;
  }
  if (node.children.length === 0) {
    return `${own}:${node.textContent}`;
  }
  return `${own}(${node.children.map((child) => skeleton(child)).join(',')})`;
}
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
  shell.fail = null;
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
  assert.notEqual(problems().textContent, micSetupModel(UNREADABLE).status, 'the unreadable state is shown');
  // The answer brings the state of the PC.
  shell.finish({ ok: true, reason: null, view: micView({ equipped: [HEADSET, MV7] }) });
  await settle();
  assert.deepEqual(ticked(), [HEADSET, MV7]);
  assert.ok(boxes().every((input) => !input.disabled));
  assert.equal(apply().disabled, true, 'nothing left to apply');
});

test('the steps the shell reports, then what the change did, show beside « Appliquer », without a toast', async () => {
  await open();
  const before = shell.view;
  tick(HEADSET, true);
  apply().click();
  await settle();
  const steps = [feedback('apply').textContent];
  assert.equal(feedback('apply').getAttribute('aria-busy'), 'true');
  for (const phase of ['applying', 'checking']) {
    emit('overlay://mic-setup-progress', { phase });
    await settle();
    steps.push(feedback('apply').textContent);
  }
  assert.deepEqual(
    steps,
    ['consent', 'applying', 'checking'].map((phase) => progressText('install', phase)),
  );
  assert.equal(new Set(steps).size, 3, 'two steps read alike');
  const answer = { ok: true, reason: null, view: micView({ equipped: [HEADSET, MV7] }) };
  shell.finish(answer);
  await settle();
  assert.equal(feedback('apply').textContent, runMessage('install', answer, before).result);
  assert.equal(feedback('apply').dataset.tone, 'done');
  assert.equal(feedback('apply').getAttribute('aria-busy'), null);
  assert.deepEqual(dom.toasts(), [], 'a toast while the page shows the result');
  // A step told with no change running is someone else's.
  emit('overlay://mic-setup-progress', { phase: 'checking' });
  await settle();
  assert.equal(feedback('apply').textContent, runMessage('install', answer, before).result);
  // The next tick clears it.
  tick(MV7, false);
  assert.equal(feedback('apply').textContent, '');
});

test('nothing moves while a change runs or once it ends: its steps, then what it did, beside the button clicked', async () => {
  for (const from of ['apply', 'component']) {
    const other = from === 'apply' ? 'component' : 'apply';
    await open();
    if (from === 'apply') {
      tick(HEADSET, true);
    }
    const clicked = from === 'apply' ? apply() : button('disable');
    const action = from === 'apply' ? 'install' : 'disable';
    // Beside the button clicked, after it and the others of its line,
    // announced as it changes.
    assert.equal(feedback(from).parentElement, clicked.parentElement, from);
    assert.equal(clicked.parentElement.lastElementChild, feedback(from), from);
    assert.ok(clicked.parentElement.classList.contains('settings-mic-act'), 'the line of the buttons is not laid out as one');
    assert.equal(feedback(from).getAttribute('role'), 'status', 'what a change does is not announced');
    assert.equal(feedback(from).textContent, '', 'something is said at rest');
    const rest = skeleton();
    clicked.click();
    await settle();
    const steps = [];
    for (const phase of ['consent', 'applying', 'checking']) {
      if (phase !== 'consent') {
        emit('overlay://mic-setup-progress', { phase });
        await settle();
      }
      assert.equal(skeleton(), rest, `the section moved at ${phase} (${from})`);
      assert.equal(feedback(other).textContent, '', `told beside the other buttons (${from})`);
      assert.equal(feedback(from).dataset.tone, 'busy');
      steps.push(feedback(from).textContent);
    }
    assert.deepEqual(steps, ['consent', 'applying', 'checking'].map((phase) => progressText(action, phase)));
    const answer = { ok: false, reason: 'cancelled', view: micView() };
    shell.finish(answer);
    await settle();
    assert.equal(skeleton(), rest, `the section moved with the outcome (${from})`);
    assert.equal(feedback(from).textContent, runMessage(action, answer).result);
    assert.equal(feedback(from).dataset.tone, 'error');
    assert.equal(feedback(other).textContent, '', `told beside the other buttons (${from})`);
  }
});

test('the component switched off says so on the line above, nothing beside its button', async () => {
  await open();
  button('disable').click();
  await settle();
  assert.equal(feedback('component').textContent, progressText('disable', 'consent'));
  const view = { ...micView(), disabled: true };
  shell.view = view;
  shell.finish({ ok: true, reason: null, view });
  await settle();
  assert.equal(feedback('component').textContent, '', 'told twice');
  assert.equal(feedback('component').dataset.tone, undefined);
  assert.equal(problems().textContent, micSetupModel(view).status);
  assert.equal(problems().hidden, false);
  // Switched on again: nothing beside the button either.
  button('enable').click();
  await settle();
  shell.view = micView();
  shell.finish({ ok: true, reason: null, view: shell.view });
  await settle();
  assert.equal(feedback('component').textContent, '');
});

// What the component's line offers, by action.
const componentActions = () => micSection().querySelectorAll('[data-mic-action]').map((node) => node.dataset.micAction);

// P2 of the third review of 2026-12-11: a click on « Désactiver » under
// what the last check found cleared it, the line above the list went and
// the list moved up during the change, then down once it ended.
// « Appliquer » with Steam's microphone ticked, which Windows refuses: the
// line above the list tells it, the state itself says nothing. What it
// tells.
async function applyRefused() {
  await open();
  const before = shell.view;
  tick(STEAM, true);
  apply().click();
  await settle();
  const refused = { ok: true, reason: null, view: micView({ refused: [STEAM] }) };
  shell.finish(refused);
  await settle();
  const said = runMessage('install', refused, before, shell.runs.at(-1).endpoints).notes.join(' ');
  assert.notEqual(said, '', 'the refusal is not told');
  assert.equal(micSetupModel(refused.view).status, '', 'the state says something itself');
  assert.equal(problems().textContent, said);
  return said;
}

test('a change started under what the last check found keeps that line until it ends, then its new state shows', async () => {
  const said = await applyRefused();
  const rest = skeleton();
  const offered = componentActions();
  button('disable').click();
  await settle();
  for (const phase of ['consent', 'applying', 'checking']) {
    if (phase !== 'consent') {
      emit('overlay://mic-setup-progress', { phase });
      await settle();
    }
    assert.equal(problems().hidden, false, `the line above the list went at ${phase}`);
    assert.equal(problems().textContent, said, `the line above the list changed at ${phase}`);
    assert.deepEqual(componentActions(), offered, `the buttons changed at ${phase}`);
    assert.equal(skeleton(), rest, `the section moved at ${phase}`);
  }
  // Its new state shows once it ends: the component is off.
  const off = { ...micView({ refused: [STEAM] }), disabled: true };
  shell.finish({ ok: true, reason: null, view: off });
  await settle();
  assert.equal(problems().textContent, micSetupModel(off).status);
  assert.deepEqual(componentActions(), ['enable', 'uninstall']);
});

// The coordinator's decision on the same review: a change that fails
// leaves what the last check found above the list.
test('a change that fails under what the last check found moves nothing, before or after', async () => {
  const said = await applyRefused();
  const rest = skeleton();
  button('disable').click();
  await settle();
  assert.equal(skeleton(), rest, 'the section moved when the change started');
  const answer = { ok: false, reason: 'cancelled', view: shell.view };
  shell.finish(answer);
  await settle();
  assert.equal(skeleton(), rest, 'the section moved when the change failed');
  assert.equal(problems().textContent, said);
  assert.equal(feedback('component').textContent, runMessage('disable', answer).result);
  assert.equal(feedback('component').dataset.tone, 'error');
  // The next tick clears it.
  tick(HEADSET, true);
  assert.equal(problems().hidden, true);
});

test('a change the shell cannot run says so beside its button and leaves what the last check found', async () => {
  const said = await applyRefused();
  const rest = skeleton();
  button('disable').click();
  await settle();
  const warn = console.warn;
  console.warn = () => {};
  try {
    shell.fail(new Error('the shell is gone'));
    await settle();
  } finally {
    console.warn = warn;
  }
  assert.equal(skeleton(), rest, 'the section moved when the change failed');
  assert.equal(problems().textContent, said);
  assert.equal(feedback('component').textContent, runMessage('disable', null).result);
  assert.equal(feedback('component').dataset.tone, 'error');
});

test('« Réparer » stays while the repair runs and goes once it checked the microphone', async () => {
  shell.view = micView({ unchecked: [MV7] });
  await open();
  const said = problems().textContent;
  assert.notEqual(said, '', 'the microphone to check is not told');
  assert.deepEqual(componentActions(), ['repair', 'disable', 'uninstall']);
  const rest = skeleton();
  button('repair').click();
  await settle();
  for (const phase of ['consent', 'applying', 'checking']) {
    if (phase !== 'consent') {
      emit('overlay://mic-setup-progress', { phase });
      await settle();
    }
    assert.equal(skeleton(), rest, `the section moved at ${phase}`);
  }
  shell.finish({ ok: true, reason: null, view: micView() });
  await settle();
  assert.deepEqual(componentActions(), ['disable', 'uninstall']);
  assert.equal(problems().hidden, true, 'something is said with nothing wrong');
});

// The rule of the stylesheet whose selector is exactly `selector`.
function ruleOf(css, selector) {
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(css)) !== null) {
    if (match[1].replace(/\/\*[\s\S]*?\*\//g, '').trim() === selector) {
      return match[2];
    }
  }
  return null;
}

test('the room of what a change says is kept from the start: two lines, beside the buttons or under them', () => {
  const css = readFileSync(new URL('../../web/app/styles/settings.css', import.meta.url), 'utf8');
  const line = ruleOf(css, '.settings-mic-act');
  assert.ok(line, 'no rule for the line of the buttons');
  assert.match(line, /flex-wrap:\s*wrap/, 'the text cannot go under the buttons');
  const box = ruleOf(css, '.settings-mic-feedback');
  assert.ok(box, 'no rule for the text beside the buttons');
  // A height, not a least height: the text never makes it grow.
  assert.match(box, /(^|[^-])height:[^;]*2 \* var\(--line-h\)/, 'no room kept for two lines');
  // Beside or under by the room left, whatever the text says.
  assert.match(box, /flex:\s*1 1 \d+(\.\d+)?em/, 'its place depends on its text');
  const text = ruleOf(css, '.settings-mic-feedback > span');
  assert.ok(text, 'no rule for the text itself');
  assert.match(text, /-webkit-line-clamp:\s*2/, 'a longer text takes more room');
  assert.match(text, /overflow:\s*hidden/, 'a longer text takes more room');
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
  assert.equal(problems().textContent, micSetupModel(shell.view).status);
});

test('a failed change says why beside « Appliquer » and keeps the ticks to try again', async () => {
  await applyHeadset();
  const answer = { ok: false, reason: 'cancelled', view: micView() };
  shell.finish(answer);
  await settle();
  assert.equal(feedback('apply').textContent, runMessage('install', answer).result);
  assert.equal(feedback('apply').dataset.tone, 'error');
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
  // What is wrong goes above the list; beside « Appliquer », what was done.
  assert.ok(problems().textContent.includes(STEAM_NAME), problems().textContent);
  assert.equal(problems().hidden, false);
  assert.equal(feedback('apply').textContent, runMessage('install', { ok: true }).result);
  assert.equal(box(STEAM).disabled, true);
  assert.deepEqual(ticked(), [MV7]);
  assert.deepEqual(shownAbove(), [MV7]);
  assert.deepEqual(inPanel(), [HEADSET, STEAM], 'the refused microphone left the panel');
});

test('what the check found reads above the list, one sentence after the other', async () => {
  await open();
  const before = shell.view;
  tick(HEADSET, true);
  tick(STEAM, true);
  apply().click();
  await settle();
  const answer = { ok: true, reason: null, view: micView({ equipped: [HEADSET, MV7], refused: [STEAM], unchecked: [HEADSET] }) };
  shell.finish(answer);
  await settle();
  const { notes } = runMessage('install', answer, before, [MV7, HEADSET, STEAM]);
  assert.equal(notes.length, 2, 'the refusal and the microphone left unchecked');
  assert.equal(problems().textContent, `${notes[0]} ${notes[1]}`);
});

test('the warning of the audio restart is said once, under the first line that offers a change', async () => {
  const warned = () =>
    micSection()
      .querySelectorAll('.settings-row')
      .filter((row) => row.textContent.includes(MIC_RESTART_WARNING))
      .map((row) => row.querySelector('.settings-label').textContent.trim());
  await open();
  assert.deepEqual(warned(), ['État']);
  // A leftover with no microphone listed: no « Appliquer », only « Tout retirer ».
  shell.view = { ...micView({ equipped: [] }), orphan: true, devices: [] };
  await open();
  assert.deepEqual(warned(), ['Composant']);
  // Reading the state again changes nothing.
  shell.view = UNREADABLE;
  await open();
  assert.deepEqual(warned(), []);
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
  const withStatus = rows.filter((row) => row.querySelectorAll('.settings-mic-status').length > 0);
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
  assert.ok(problems().textContent.includes('« Réparer »'), problems().textContent);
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
  // P3.2 of the second review: refused again, it is told, not said to
  // receive the soundboard.
  shell.finish({ ok: true, reason: null, view: micView({ retry: [STEAM] }) });
  await settle();
  assert.ok(problems().textContent.includes(STEAM_NAME), problems().textContent);
  assert.deepEqual(ticked(), [MV7]);
});

test('a second click during a change starts nothing', async () => {
  await open();
  button('disable').click();
  await settle();
  // A click queued before the buttons went off.
  button('uninstall').click();
  apply().click();
  await settle();
  assert.deepEqual(shell.runs, [{ action: 'disable' }]);
  assert.deepEqual(busy(), [button('disable').textContent.trim()]);
  shell.finish({ ok: true, reason: null, view: micView() });
  await settle();
  assert.deepEqual(busy(), []);
});

test('the line of what is wrong is hidden while nothing is, and says what is', async () => {
  await open();
  assert.equal(micSection().querySelectorAll('.settings-mic-status').length, 1, 'one line of what is wrong');
  assert.equal(problems().textContent, '');
  assert.equal(problems().hidden, true, 'an empty line takes room');
  shell.view = micView({ silent: [MV7] });
  await open();
  assert.equal(problems().hidden, false);
  assert.ok(problems().textContent.includes('« Shure MV7 »'), problems().textContent);
  assert.ok(button('repair'), '« Réparer » is not offered');
  // A change running is told beside its button, not on that line.
  shell.view = micView();
  await open();
  button('disable').click();
  await settle();
  assert.equal(problems().hidden, true);
  assert.equal(feedback('component').textContent, progressText('disable', 'consent'));
});

test('a step the shell does not name leaves the step told as it is', async () => {
  await applyHeadset();
  emit('overlay://mic-setup-progress', { phase: 'checking' });
  await settle();
  const step = feedback('apply').textContent;
  assert.equal(step, progressText('install', 'checking'));
  for (const payload of [{}, { phase: 2 }, null]) {
    emit('overlay://mic-setup-progress', payload);
    await settle();
    assert.equal(feedback('apply').textContent, step, JSON.stringify(payload));
  }
});

test('a state that cannot be read shows no list, and is read again on demand without a change', async () => {
  shell.view = UNREADABLE;
  await open();
  assert.equal(problems().textContent, micSetupModel(UNREADABLE).status);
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
  assert.ok(problems().getAttribute('role') === 'status', 'what is wrong is not announced');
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
  // P3.4 of the second review: none equipped, every one in one list, with
  // no panel to open.
  shell.view = micView({ equipped: [] });
  await open();
  assert.equal(toggle(), null, 'a panel to open');
  assert.deepEqual(shownAbove(), [HEADSET, MV7, STEAM]);
  assert.equal(lists().length, 1);
  assert.equal(micSection().querySelectorAll('.settings-mic-devices').length, 1, 'the list has no frame');
  assert.ok(lists()[0].hidden !== true);
});

test('the panel starts folded, and opens and folds on demand', async () => {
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

test('once a microphone is applied from none, the others fold under their toggle', async () => {
  shell.view = micView({ equipped: [] });
  await open();
  assert.equal(toggle(), null);
  tick(MV7, true);
  apply().click();
  await settle();
  // The view the run started from: one list still, whatever is read
  // meanwhile.
  emit('overlay://mic-devices-changed', null);
  await settle();
  assert.equal(toggle(), null, 'the list split during the run');
  assert.deepEqual(shownAbove(), [HEADSET, MV7, STEAM]);
  shell.finish({ ok: true, reason: null, view: micView({ equipped: [MV7] }) });
  await settle();
  assert.deepEqual(shownAbove(), [MV7]);
  assert.deepEqual(inPanel(), [HEADSET, STEAM]);
  assert.deepEqual(folded(), FOLDED);
});
