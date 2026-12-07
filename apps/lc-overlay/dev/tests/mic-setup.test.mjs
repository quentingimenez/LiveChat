// « Micro (soundboard) » settings section. Protects what the section offers
// for each state of the soundboard microphone (core/mic-setup.js): the
// loading state until the shell sends an object, the microphones it lists
// (malformed entries left out) and the one the actions apply to, the one
// action that fixes the state (install, repair, move, enable), a status and
// labelled actions in every state with « Retirer » as the only danger, the
// test sound only when it can be heard, a toast of its own for every outcome,
// its texts, and the wiring to the shell's three commands.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  MIC_RESTART_WARNING,
  MIC_SECTION_TITLE,
  MIC_TEST_HINT,
  micSetupModel,
  runMessage,
  sameEndpoint,
  testMessage,
} from '../../web/app/core/mic-setup.js';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');

const HEADSET = '{0.0.1.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';
const devices = [
  { id: HEADSET, name: 'Casque', default: true },
  { id: MV7, name: 'Shure MV7', default: false },
];

function view(changes = {}) {
  return {
    available: true,
    unavailableReason: null,
    bundledVersion: 1,
    installed: false,
    installedVersion: null,
    endpoint: null,
    endpointName: null,
    disabled: false,
    needsRepair: false,
    orphan: false,
    devices,
    ...changes,
  };
}

// As the shell reports it: the registry keeps the GUID in lower case.
const installedOnMv7 = (changes = {}) =>
  view({ installed: true, installedVersion: 1, endpoint: MV7.toLowerCase(), endpointName: 'Shure MV7', ...changes });

const actions = (model) => model.actions.map((item) => item.action);
const primary = (model) => model.actions.filter((item) => item.primary).map((item) => item.action);
const nonEmpty = (text) => typeof text === 'string' && text.trim().length > 0;

const unplugged = (changes = {}) => installedOnMv7({ endpointName: null, devices: [devices[0]], ...changes });

// Every state the shell can report, as [name, view, picked microphone].
const STATES = [
  ['a build without the component', view({ available: false, unavailableReason: 'missing_helper' })],
  ['a build for another system', view({ available: false, unavailableReason: 'windows_only' })],
  ['an unreadable state', view({ available: false, unavailableReason: 'status_failed' })],
  ['an unavailable state without a reason', view({ available: false })],
  ['not installed', view()],
  ['not installed, another microphone picked', view(), MV7],
  ['not installed, no microphone', view({ devices: [] })],
  ['a leftover registration', view({ orphan: true })],
  ['a leftover registration, no microphone', view({ orphan: true, devices: [] })],
  ['installed', installedOnMv7()],
  ['installed, another microphone picked', installedOnMv7(), HEADSET],
  ['installed on an unplugged microphone', unplugged()],
  ['installed on an unplugged microphone, none left', unplugged({ devices: [] })],
  ['a repair needed', installedOnMv7({ needsRepair: true })],
  ['a repair needed, disabled', installedOnMv7({ needsRepair: true, disabled: true })],
  ['a repair needed on an unplugged microphone', unplugged({ needsRepair: true })],
  ['disabled', installedOnMv7({ disabled: true })],
  ['disabled, another microphone picked', installedOnMv7({ disabled: true }), HEADSET],
];

const RUN_ACTIONS = ['install', 'repair', 'uninstall', 'disable', 'enable'];
const RUN_REASONS = ['cancelled', 'busy', 'unavailable', 'bad_endpoint', 'no_user', 'not_installed', 'missing_dll', 'services'];
const TEST_REASONS = ['busy', 'mic_idle', 'access_denied', 'incompatible'];

test('nothing is offered while the state loads', () => {
  const model = micSetupModel(null);
  assert.equal(model.loading, true);
  assert.deepEqual(model.actions, []);
  assert.equal(model.canTest, false);
});

test('a build without the component says so and offers nothing', () => {
  const model = micSetupModel(view({ available: false, unavailableReason: 'missing_helper' }));
  assert.match(model.status, /pas fourni avec cette version/);
  assert.deepEqual(model.actions, []);
  assert.equal(model.canTest, false);
  const unreadable = micSetupModel(view({ available: false, unavailableReason: 'status_failed' }));
  assert.deepEqual(actions(unreadable), ['refresh'], 'an unreadable state can be read again');
});

test('not installed: one install action, on the default microphone unless another is picked', () => {
  const model = micSetupModel(view());
  assert.deepEqual(actions(model), ['install']);
  assert.equal(model.actions[0].endpoint, HEADSET);
  assert.equal(model.selectedId, HEADSET);
  assert.equal(model.canTest, false, 'nothing to hear before the install');
  const picked = micSetupModel(view(), MV7);
  assert.equal(picked.actions[0].endpoint, MV7);
  const unplugged = micSetupModel(view(), '{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}');
  assert.equal(unplugged.actions[0].endpoint, HEADSET, 'an unplugged pick falls back to the default');
});

test('the list marks the default microphone', () => {
  const labels = micSetupModel(view()).devices.map((device) => device.label);
  assert.deepEqual(labels, ['Casque (par défaut)', 'Shure MV7']);
});

test('without any microphone nothing can be installed', () => {
  const model = micSetupModel(view({ devices: [] }));
  assert.match(model.status, /Aucun micro détecté/);
  assert.deepEqual(model.actions, []);
});

test('a leftover registration can be removed or installed over', () => {
  const model = micSetupModel(view({ orphan: true }));
  assert.deepEqual(actions(model), ['install', 'uninstall']);
  assert.match(model.status, /reste d’installation/);
});

test('installed: it names its microphone, selects it whatever the case of the ID, and can be tested', () => {
  const model = micSetupModel(installedOnMv7());
  assert.match(model.status, /Installé sur « Shure MV7 »/);
  assert.equal(model.selectedId, MV7);
  assert.deepEqual(actions(model), ['disable', 'uninstall']);
  assert.deepEqual(primary(model), []);
  assert.equal(model.canTest, true);
  assert.equal(model.actions.find((item) => item.action === 'uninstall').danger, true);
});

test('picking another microphone offers to move the component there', () => {
  const model = micSetupModel(installedOnMv7(), HEADSET);
  assert.deepEqual(actions(model), ['install', 'disable', 'uninstall']);
  assert.equal(model.actions[0].endpoint, HEADSET);
  assert.match(model.actions[0].label, /Déplacer/);
});

test('an unplugged microphone is said so, and moving is the main action', () => {
  const model = micSetupModel(installedOnMv7({ endpointName: null, devices: [devices[0]] }));
  assert.match(model.status, /micro débranché/);
  assert.deepEqual(primary(model), ['install']);
  assert.equal(model.actions[0].endpoint, HEADSET);
});

test('a repair comes first and the test waits for it', () => {
  const model = micSetupModel(installedOnMv7({ needsRepair: true }));
  assert.deepEqual(primary(model), ['repair']);
  assert.equal(actions(model)[0], 'repair');
  assert.match(model.status, /réparation est nécessaire/);
  assert.equal(model.canTest, false);
});

test('a disabled component offers to enable it, not to test it', () => {
  const model = micSetupModel(installedOnMv7({ disabled: true }));
  assert.deepEqual(actions(model), ['enable', 'uninstall']);
  assert.deepEqual(primary(model), ['enable']);
  assert.match(model.status, /Désactivé/);
  assert.equal(model.canTest, false);
});

test('anything but an object from the shell is still loading, with nothing to show or do', () => {
  for (const shellView of [null, undefined, '', 'ready', 0, 42, true]) {
    const name = `${typeof shellView} ${String(shellView)}`;
    const model = micSetupModel(shellView, MV7);
    assert.equal(model.loading, true, `${name} is not the loading state`);
    assert.equal(model.available, false, `${name}: nothing is available while loading`);
    assert.ok(nonEmpty(model.status), `${name}: the loading state says nothing`);
    assert.deepEqual(model.actions, [], `${name}: an action is offered while loading`);
    assert.deepEqual(model.devices, [], `${name}: a microphone is listed while loading`);
    assert.equal(model.selectedId, null, `${name}: a microphone is selected while loading`);
    assert.equal(model.canTest, false, `${name}: the test sound is offered while loading`);
  }
});

test('every state read from the shell has a status, every action a label, and « Retirer » is the only danger', () => {
  for (const [name, shellView, selectedId] of STATES) {
    const model = micSetupModel(shellView, selectedId);
    assert.equal(model.loading, false, `${name}: a state read from the shell is still loading`);
    assert.ok(nonEmpty(model.status), `${name}: empty status`);
    for (const item of model.actions) {
      assert.ok(nonEmpty(item.label), `${name}: « ${item.action} » has no label`);
      assert.equal(item.danger === true, item.action === 'uninstall', `${name}: « ${item.action} » danger is wrong`);
    }
  }
});

test('exactly the action that fixes the state is the main one', () => {
  const cases = [
    ['an unreadable state is read again', view({ available: false, unavailableReason: 'status_failed' }), null, ['refresh']],
    ['not installed: install', view(), null, ['install']],
    ['not installed, another microphone picked: install there', view(), MV7, ['install']],
    ['a leftover registration: install over it', view({ orphan: true }), null, ['install']],
    ['installed and working: nothing to fix', installedOnMv7(), null, []],
    ['another microphone picked while the component works there: moving is not the main action', installedOnMv7(), HEADSET, []],
    ['unplugged: moving', unplugged(), null, ['install']],
    ['a repair needed: repair, not enable', installedOnMv7({ needsRepair: true, disabled: true }), null, ['repair']],
    ['a repair needed on an unplugged microphone: repair, not move', unplugged({ needsRepair: true }), null, ['repair']],
    ['disabled: enable', installedOnMv7({ disabled: true }), null, ['enable']],
  ];
  for (const [name, shellView, selectedId, expected] of cases) {
    assert.deepEqual(primary(micSetupModel(shellView, selectedId)), expected, name);
  }
});

test('a build for another system says so in its own words and offers nothing, like a build without the component', () => {
  const other = micSetupModel(view({ available: false, unavailableReason: 'windows_only' }));
  const missing = micSetupModel(view({ available: false, unavailableReason: 'missing_helper' }));
  const unreadable = micSetupModel(view({ available: false, unavailableReason: 'status_failed' }));
  assert.deepEqual(other.actions, [], 'reading the state again cannot help');
  assert.equal(other.canTest, false);
  assert.ok(nonEmpty(other.status));
  assert.notEqual(other.status, unreadable.status, 'the system is the reason, not an unreadable state');
  assert.notEqual(other.status, missing.status, 'another reason than a missing component');
});

test('malformed microphones from the shell are left out of the list', () => {
  const malformed = [null, undefined, 'Casque', { name: 'Sans ID' }, { id: 7, name: 'ID numérique' }, { id: '', name: 'ID vide' }];
  for (const entry of malformed) {
    const name = JSON.stringify(entry) ?? 'undefined';
    const model = micSetupModel(view({ devices: [entry, devices[1]] }));
    assert.deepEqual(model.devices.map((device) => device.id), [MV7], `${name} is listed`);
    assert.equal(model.selectedId, MV7, `${name} is selected`);
  }
  const none = micSetupModel(view({ devices: malformed }));
  assert.deepEqual(none.devices, []);
  assert.deepEqual(none.actions, [], 'nothing to install on');
  for (const notAList of [undefined, null, 'Casque', { id: HEADSET, name: 'Casque' }]) {
    assert.deepEqual(micSetupModel(view({ devices: notAList })).devices, [], `${JSON.stringify(notAList)} is listed`);
  }
});

test('the default microphone is picked even when it is not first in the list', () => {
  const model = micSetupModel(view({ devices: [devices[1], devices[0]] }));
  assert.equal(model.selectedId, HEADSET);
  assert.equal(model.actions[0].endpoint, HEADSET);
  const noDefault = micSetupModel(view({ devices: [devices[1], { ...devices[0], default: false }] }));
  assert.equal(noDefault.selectedId, MV7, 'without a default, the first one');
});

test('endpoint IDs compare without case and never match a missing ID', () => {
  assert.equal(sameEndpoint(MV7, MV7.toLowerCase()), true);
  assert.equal(sameEndpoint(MV7, HEADSET), false);
  assert.equal(sameEndpoint(null, null), false);
  assert.equal(sameEndpoint(undefined, MV7), false);
});

test('every action outcome has its toast, failures as errors', () => {
  for (const action of ['install', 'repair', 'uninstall', 'disable', 'enable']) {
    const done = runMessage(action, { ok: true });
    assert.equal(done.error, false, action);
    assert.ok(done.text.length > 0, action);
  }
  assert.deepEqual(runMessage('install', { ok: false, reason: 'cancelled' }), {
    text: 'Autorisation refusée : rien n’a changé.',
    error: true,
  });
  assert.match(runMessage('install', { ok: false, reason: 'services' }).text, /redémarre le PC/);
  assert.match(runMessage('repair', { ok: false, reason: 'registry' }).text, /\(registry\)/, 'an unexpected reason is named');
  assert.equal(runMessage('repair', null).error, true, 'a broken IPC call is a failure');
});

test('the test sound explains why nothing was heard', () => {
  assert.deepEqual(testMessage({ ok: true, readers: 1 }), { text: 'Son de test envoyé dans le micro.', error: false });
  assert.match(testMessage({ ok: false, reason: 'mic_idle' }).text, /Aucune application n’utilise le micro/);
  assert.match(testMessage({ ok: false, reason: 'incompatible' }).text, /Réparer/);
  assert.equal(testMessage({ ok: false, reason: 'whatever' }).error, true);
  assert.equal(testMessage(null).error, true);
});

test('each successful change has its own toast, and an unknown one still gets one', () => {
  const generic = runMessage('reboot', { ok: true });
  assert.equal(generic.error, false);
  assert.ok(nonEmpty(generic.text), 'an unknown action gets no toast');
  const texts = RUN_ACTIONS.map((action) => {
    const done = runMessage(action, { ok: true });
    assert.notEqual(done.text, generic.text, `« ${action} » only gets the generic toast`);
    return done.text;
  });
  assert.equal(new Set(texts).size, RUN_ACTIONS.length, 'two actions share a toast');
});

test('every known failure of a change is explained in its own words', () => {
  const generic = runMessage('install', { ok: false }).text;
  const stem = generic.replace(/\.$/, '');
  const texts = RUN_REASONS.map((reason) => {
    const failed = runMessage('install', { ok: false, reason });
    assert.equal(failed.error, true, reason);
    assert.ok(nonEmpty(failed.text), `${reason}: empty toast`);
    assert.ok(!failed.text.startsWith(stem), `${reason} falls back to the generic failure`);
    assert.ok(!failed.text.includes(`(${reason})`), `${reason} is shown as a code, not explained`);
    return failed.text;
  });
  assert.equal(new Set(texts).size, RUN_REASONS.length, 'two reasons share a toast');
});

test('an unexpected failure of a change only adds its reason to the generic toast', () => {
  const generic = runMessage('repair', { ok: false });
  assert.equal(generic.error, true);
  assert.ok(nonEmpty(generic.text));
  for (const response of [null, undefined, {}, { ok: false, reason: '' }, { ok: false, reason: null }]) {
    assert.deepEqual(runMessage('repair', response), generic, `${JSON.stringify(response)} is not the generic failure`);
  }
  const named = runMessage('repair', { ok: false, reason: 'registry' });
  assert.equal(named.error, true);
  assert.ok(named.text.includes(' (registry)'), 'the reason is not named');
  assert.equal(named.text.replace(' (registry)', ''), generic.text, 'the reason is not the only difference');
});

test('every known reason the test sound failed has its own toast', () => {
  const generic = testMessage({ ok: false, reason: 'whatever' });
  assert.ok(nonEmpty(generic.text), 'an unexpected failure gets no toast');
  assert.deepEqual(testMessage({ ok: false }), generic);
  const texts = TEST_REASONS.map((reason) => {
    const failed = testMessage({ ok: false, reason });
    assert.equal(failed.error, true, reason);
    assert.ok(nonEmpty(failed.text), `${reason}: empty toast`);
    assert.notEqual(failed.text, generic.text, `${reason} falls back to the generic failure`);
    return failed.text;
  });
  assert.equal(new Set(texts).size, TEST_REASONS.length, 'two reasons share a toast');
  assert.notEqual(testMessage({ ok: true }).text, generic.text, 'a success reads like a failure');
});

test('the section has a title, the test sound a hint, and the warning names the UAC prompt and the audio restart', () => {
  assert.ok(nonEmpty(MIC_SECTION_TITLE), 'the section has no title');
  assert.ok(nonEmpty(MIC_TEST_HINT), 'the test sound has no hint');
  assert.match(MIC_RESTART_WARNING, /administrateur/, 'the UAC prompt is not announced');
  assert.match(MIC_RESTART_WARNING, /redémarre le son/, 'the audio restart is not announced');
});

test('the settings page shows the section after the sound settings and refreshes it on opening', () => {
  const settings = read('web/app/views/settings.js');
  assert.match(settings, /renderSound\(settings\),\s*renderMicSetup\(\),/, 'the section is not after « Son »');
  assert.match(settings, /export function openSettings\(\) \{[\s\S]*?loadMicSetup\(\);[\s\S]*?\n\}/, 'opening the page does not read the state again');
});

test('the section talks to the shell through its three board commands', () => {
  const section = read('web/app/views/mic-settings.js');
  for (const command of ['mic_setup_status', 'mic_setup_run', 'mic_test_sound']) {
    assert.match(section, new RegExp(`invoke\\('${command}'`), `${command} is not invoked`);
  }
  assert.match(section, /hint\(MIC_RESTART_WARNING\)/, 'the audio restart is not announced');
  assert.match(section, /hint\(MIC_TEST_HINT\)/, 'the test sound is not explained');
  assert.match(section, /section\(MIC_SECTION_TITLE,/, 'the section is not titled');
  const commands = read('src/commands.rs');
  const lib = read('src/lib.rs');
  const matrixStart = commands.indexOf('const COMMAND_MATRIX');
  const boardStart = commands.indexOf('"board",', matrixStart);
  const board = commands.slice(boardStart, commands.indexOf('];', boardStart));
  assert.ok(matrixStart >= 0 && boardStart > matrixStart, 'the board entry of COMMAND_MATRIX is missing');
  for (const command of ['mic_setup_status', 'mic_setup_run', 'mic_test_sound']) {
    assert.match(board, new RegExp(`"${command}",`), `${command} is missing from the board's IPC matrix`);
    assert.match(commands, new RegExp(`ensure_allowed\\(&window, "${command}"\\)`), `${command} is not restricted`);
    assert.match(lib, new RegExp(`commands::${command},`), `${command} is not registered`);
  }
});
