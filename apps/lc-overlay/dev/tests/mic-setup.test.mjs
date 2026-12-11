// « Micro (soundboard) » settings section and the Soundboard tab's banner.
// Protects what core/mic-setup.js offers for each state of the soundboard
// microphones: the loading state until the shell sends an object, one box
// per microphone (malformed entries left out) ticked on the ones the
// component is meant to be on, unplugged, disabled and lost ones marked,
// no more ticks than the helper accepts,
// « Appliquer » enabled exactly when the ticks differ from the PC and the
// one run it starts for all of them, the repair, switch and « Tout retirer »
// actions apart, a status in every state with « Tout retirer » as the only
// danger, the test sound only when it can be heard, the banner of the
// Soundboard tab whenever the sounds reach no microphone, a toast of its own
// for every outcome, its texts, and the wiring to the shell's three
// commands. Since 2026-12-11 (Steam Streaming Microphone): a microphone
// Windows runs no effect on can never be ticked and says why, one the
// component was never seen running on stays ticked and says so, each step
// of a change has its words, and what the check found is told after it.
// The microphones the component is meant to be on are shown above the
// others, which start folded unless none is; a tick moves none of them.
// Since the review of 2026-12-11: « Réparer » checks a microphone never seen
// running once it records, a refusal without a driver to tie it to keeps
// its box, and a run that saw the component nowhere says so.
// Since the second review of 2026-12-11: a microphone the component never
// started on, with nothing to show it loads anywhere, is labelled, « Réparer
// » tries it once more and never loops; a disabled component is enabled
// before any check; a microphone ticked again that Windows still refuses is
// told; the status line says only what is wrong, never the microphones the
// list names.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  MIC_RESTART_WARNING,
  MIC_SECTION_TITLE,
  MIC_TAG_DEFAULT,
  MIC_TAG_LOST,
  MIC_TAG_REFUSED,
  MIC_TAG_SILENT,
  MIC_TAG_UNCHECKED,
  MIC_TEST_HINT,
  micBanner,
  micSetupModel,
  progressText,
  runMessage,
  sameEndpoint,
  testMessage,
} from '../../web/app/core/mic-setup.js';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');

const HEADSET = '{0.0.1.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';
const USB = '{0.0.1.00000000}.{DDDDDDDD-0000-0000-0000-000000000000}';
const STEAM = '{0.0.1.00000000}.{B561A736-4331-45AF-B205-C494DBB59FB1}';
const steam = { id: STEAM, name: 'Microphone (Steam Streaming Microphone)', default: false, equipped: false, lost: false, refused: true, unplugged: false };
const headset = { id: HEADSET, name: 'Casque', default: true, equipped: false, lost: false, unplugged: false };
const mv7 = { id: MV7, name: 'Shure MV7', default: false, equipped: false, lost: false, unplugged: false };
const devices = [headset, mv7];

function view(changes = {}) {
  return {
    available: true,
    unavailableReason: null,
    bundledVersion: 1,
    installed: false,
    installedVersion: null,
    disabled: false,
    needsRepair: false,
    orphan: false,
    devices,
    ...changes,
  };
}

// As the shell reports it: the component on the MV7.
const onMv7 = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [headset, { ...mv7, equipped: true }], ...changes });
// On the MV7 and the headset.
const onBoth = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [{ ...headset, equipped: true }, { ...mv7, equipped: true }], ...changes });
// Only on a USB microphone that is unplugged.
const unplugged = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [headset, mv7, { id: USB, name: 'Micro USB', default: false, equipped: true, lost: false, unplugged: true }], ...changes });
// Windows took it off the MV7 (driver update).
const lostMv7 = (changes = {}) =>
  view({ installed: true, installedVersion: 1, needsRepair: true, devices: [headset, { ...mv7, lost: true }], ...changes });
// On the MV7, Steam's microphone refused by Windows.
const refusedSteam = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [headset, { ...mv7, equipped: true }, steam], ...changes });
// On the MV7, never seen running there.
const uncheckedMv7 = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [headset, { ...mv7, equipped: true, unchecked: true }], ...changes });
// The same, the MV7 unplugged.
const uncheckedUnplugged = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [headset, { ...mv7, equipped: true, unchecked: true, unplugged: true }], ...changes });
// On the MV7; Windows ran no effect on Steam's microphone, whose driver gave
// nothing to tie the refusal to.
const retrySteam = (changes = {}) =>
  view({ installed: true, installedVersion: 1, devices: [headset, { ...mv7, equipped: true }, { ...steam, refused: false, retry: true }], ...changes });
// Only on Steam's microphone, where the component never started while
// nothing showed it loads anywhere: once (`silent`), then again after a
// repair (`silentAgain`).
const silentSteam = (changes = {}, flag = 'silent') =>
  view({ installed: true, installedVersion: 1, devices: [headset, mv7, { ...steam, refused: false, equipped: true, [flag]: true }], ...changes });
const silentAgainSteam = (changes = {}) => silentSteam(changes, 'silentAgain');
const STEAM_NAMED = '« Microphone \\(Steam Streaming Microphone\\) »';

const actions = (model) => model.actions.map((item) => item.action);
const primary = (model) => model.actions.filter((item) => item.primary).map((item) => item.action);
const ticked = (model) => model.devices.filter((device) => device.checked).map((device) => device.id);
const nonEmpty = (text) => typeof text === 'string' && text.trim().length > 0;

// Every state the shell can report, as [name, view, ticks].
const STATES = [
  ['a build without the component', view({ available: false, unavailableReason: 'missing_helper' })],
  ['a build for another system', view({ available: false, unavailableReason: 'windows_only' })],
  ['an unreadable state', view({ available: false, unavailableReason: 'status_failed' })],
  ['an unavailable state without a reason', view({ available: false })],
  ['not installed', view()],
  ['not installed, a microphone ticked', view(), [MV7]],
  ['not installed, no microphone', view({ devices: [] })],
  ['a leftover', view({ orphan: true })],
  ['a leftover, no microphone', view({ orphan: true, devices: [] })],
  ['on one microphone', onMv7()],
  ['on one microphone, another ticked too', onMv7(), [MV7, HEADSET]],
  ['on two microphones', onBoth()],
  ['on two microphones, one unticked', onBoth(), [HEADSET]],
  ['on two microphones, none ticked', onBoth(), []],
  ['on an unplugged microphone', unplugged()],
  ['installed on none', view({ installed: true, installedVersion: 1 })],
  ['a microphone lost to Windows', lostMv7()],
  ['a repair needed, disabled', onMv7({ needsRepair: true, disabled: true })],
  ['disabled', onMv7({ disabled: true })],
  ['a microphone refused by Windows', refusedSteam()],
  ['a microphone refused by Windows, ticked', refusedSteam(), [MV7, STEAM]],
  ['only a microphone refused by Windows', view({ devices: [headset, steam] })],
  ['a microphone never seen running', uncheckedMv7()],
  ['a microphone never seen running, unplugged', uncheckedUnplugged()],
  ['a microphone refused without a driver', retrySteam()],
  ['a microphone refused without a driver, ticked', retrySteam(), [MV7, STEAM]],
  ['a microphone never seen running, disabled', uncheckedMv7({ disabled: true })],
  ['a microphone the component never started on', silentSteam()],
  ['a microphone the component never started on, disabled', silentSteam({ disabled: true })],
  ['a microphone the component never started on again', silentAgainSteam()],
];

// The states where nothing is wrong: the status line has nothing to say.
const QUIET = new Set([
  'on one microphone',
  'on one microphone, another ticked too',
  'on two microphones',
  'on two microphones, one unticked',
  'on two microphones, none ticked',
  'a microphone refused by Windows',
  'a microphone refused by Windows, ticked',
  'a microphone refused without a driver',
  'a microphone refused without a driver, ticked',
]);

const RUN_ACTIONS = ['install', 'repair', 'uninstall', 'disable', 'enable'];
const RUN_REASONS = ['cancelled', 'busy', 'unavailable', 'bad_endpoint', 'too_many', 'no_user', 'not_installed', 'missing_dll', 'services', 'not_loaded'];
const TEST_REASONS = ['busy', 'mic_idle', 'access_denied', 'incompatible'];

test('nothing is offered while the state loads', () => {
  const model = micSetupModel(null);
  assert.equal(model.loading, true);
  assert.deepEqual(model.actions, []);
  assert.equal(model.apply, null);
  assert.equal(model.canTest, false);
});

test('a build without the component says so and offers nothing', () => {
  const model = micSetupModel(view({ available: false, unavailableReason: 'missing_helper' }));
  assert.match(model.status, /pas fourni avec cette version/);
  assert.deepEqual(model.actions, []);
  assert.equal(model.apply, null);
  assert.equal(model.canTest, false);
  const unreadable = micSetupModel(view({ available: false, unavailableReason: 'status_failed' }));
  assert.deepEqual(actions(unreadable), ['refresh'], 'an unreadable state can be read again');
});

test('not installed: nothing ticked, « Appliquer » waits for a tick then installs on the ticked ones', () => {
  const model = micSetupModel(view());
  assert.deepEqual(ticked(model), []);
  assert.equal(model.apply.enabled, false, 'nothing to apply yet');
  assert.deepEqual(model.actions, []);
  assert.match(model.status, /Aucun micro équipé/);
  assert.equal(model.canTest, false, 'nothing to hear before the install');
  const picked = micSetupModel(view(), [MV7, HEADSET]);
  assert.deepEqual(ticked(picked), [HEADSET, MV7], 'in the order of the list');
  assert.equal(picked.apply.enabled, true);
  assert.equal(picked.apply.primary, true);
  assert.deepEqual(picked.apply.run, { action: 'install', endpoints: [HEADSET, MV7] });
});

test('the list marks the default microphone', () => {
  const model = micSetupModel(view());
  assert.deepEqual(
    model.devices.map((device) => [device.name, device.tags]),
    [
      ['Casque', [MIC_TAG_DEFAULT]],
      ['Shure MV7', []],
    ],
  );
});

test('without any microphone nothing can be applied', () => {
  const model = micSetupModel(view({ devices: [] }));
  assert.match(model.status, /Aucun micro détecté/);
  assert.equal(model.apply, null);
  assert.deepEqual(model.actions, []);
});

test('a leftover can be removed, or set over by applying ticks', () => {
  const model = micSetupModel(view({ orphan: true }));
  assert.deepEqual(actions(model), ['uninstall']);
  assert.match(model.status, /reste d’installation/);
  // On no listed microphone and nothing ticked: « Tout retirer » is the
  // way, « Appliquer » has nothing to do.
  assert.equal(model.apply.enabled, false);
  assert.equal(micSetupModel(view({ orphan: true }), [MV7]).apply.enabled, true);
});

test('a leftover on a microphone that still carries the component is applied as it is', () => {
  // Without a record, ticks equal to the microphones carrying it still
  // have something to apply: the record, and the test sound after it.
  const leftover = view({ orphan: true, devices: [headset, { ...mv7, equipped: true }] });
  const model = micSetupModel(leftover);
  assert.deepEqual(ticked(model), [MV7]);
  assert.equal(model.apply.enabled, true, 'only « Tout retirer » then reinstalling');
  assert.equal(model.apply.primary, true);
  assert.deepEqual(model.apply.run, { action: 'install', endpoints: [MV7] });
  assert.deepEqual(micSetupModel(leftover, []).apply.run, { action: 'uninstall' });
});

test('no more microphones than the helper accepts can be ticked', () => {
  const six = [1, 2, 3, 4, 5, 6].map((n) => ({
    id: `{0.0.1.00000000}.{${String(n).repeat(8)}-0000-0000-0000-000000000000}`,
    name: `Micro ${n}`,
    default: false,
    equipped: false,
    lost: false,
    unplugged: false,
  }));
  const ids = six.map((device) => device.id);
  const limited = view({ devices: six, maxMicrophones: 4 });
  const blocked = (model) => model.devices.filter((device) => device.blocked).map((device) => device.id);
  const three = micSetupModel(limited, ids.slice(0, 3));
  assert.deepEqual(blocked(three), []);
  assert.equal(three.limit, null, 'nothing to say below the limit');
  const four = micSetupModel(limited, ids.slice(0, 4));
  assert.deepEqual(blocked(four), ids.slice(4), 'the boxes left are not offered');
  assert.equal(four.limit, '4 micros au plus.');
  assert.equal(four.apply.enabled, true);
  // Past the limit (a view from elsewhere): nothing to apply the helper
  // would refuse.
  assert.equal(micSetupModel(limited, ids.slice(0, 5)).apply.enabled, false);
  // A view without the limit, or with a limit that cannot be one, limits
  // nothing: the helper refuses what it cannot take.
  for (const maxMicrophones of [undefined, 0, -1, 2.5, '4']) {
    const model = micSetupModel(view({ devices: six, maxMicrophones }), ids.slice(0, 5));
    assert.deepEqual(blocked(model), [], `maxMicrophones ${maxMicrophones}`);
    assert.equal(model.limit, null, `maxMicrophones ${maxMicrophones}`);
    assert.equal(model.apply.enabled, true, `maxMicrophones ${maxMicrophones}`);
  }
});

test('several silent microphones say why, in the status and the banner alike', () => {
  const silent = (...states) =>
    view({
      installed: true,
      installedVersion: 1,
      devices: states.map((state, n) => ({
        ...mv7,
        id: `{0.0.1.00000000}.{${String(n + 1).repeat(8)}-0000-0000-0000-000000000000}`,
        name: `Micro ${n + 1}`,
        equipped: true,
        unplugged: state === 'unplugged',
        disabled: state === 'disabled',
      })),
    });
  const cases = [
    [['unplugged', 'unplugged'], 'débranchés'],
    [['disabled', 'disabled'], 'désactivés dans Windows'],
    [['unplugged', 'disabled'], 'débranchés ou désactivés dans Windows'],
  ];
  for (const [states, why] of cases) {
    const shell = silent(...states);
    assert.equal(micSetupModel(shell).status, `Les micros équipés sont ${why}.`, states.join('+'));
    assert.equal(micSetupModel(shell).canTest, false, states.join('+'));
    assert.equal(micBanner(shell).text, `Les micros équipés sont ${why} : tes sons ne partent pas dans ton micro.`, states.join('+'));
  }
});

test('one equipped microphone that records is enough: the others are named, the test sound offered, no banner', () => {
  for (const off of [{ unplugged: true }, { disabled: true }]) {
    const shell = view({ installed: true, installedVersion: 1, devices: [{ ...headset, equipped: true }, { ...mv7, equipped: true, ...off }] });
    const model = micSetupModel(shell);
    assert.equal(model.status, '', JSON.stringify(off));
    assert.equal(model.canTest, true, JSON.stringify(off));
    assert.equal(micBanner(shell), null, JSON.stringify(off));
  }
});

test('a microphone disabled in Windows is told apart from an unplugged one', () => {
  const off = (changes = {}) =>
    view({ installed: true, installedVersion: 1, devices: [headset, { ...mv7, equipped: true, disabled: true }], ...changes });
  const model = micSetupModel(off());
  const mic = model.devices.find((device) => device.id === MV7);
  assert.equal(mic.disabled, true);
  assert.equal(mic.unplugged, false);
  assert.equal(mic.state, 'désactivé dans Windows');
  assert.equal(model.status, 'Le micro équipé est désactivé dans Windows.');
  assert.equal(model.canTest, false, 'nothing records there');
  assert.equal(micBanner(off()).text, 'Le micro équipé, « Shure MV7 », est désactivé dans Windows : tes sons ne partent pas dans ton micro.');
  assert.equal(micSetupModel(unplugged()).devices.find((device) => device.id === USB).state, 'débranché');
  assert.equal(micSetupModel(onMv7()).devices.find((device) => device.id === MV7).state, null);
  // Several equipped, none recording.
  const both = view({
    installed: true,
    installedVersion: 1,
    devices: [{ ...headset, equipped: true, unplugged: true }, { ...mv7, equipped: true, disabled: true }],
  });
  assert.equal(micSetupModel(both).status, 'Les micros équipés sont débranchés ou désactivés dans Windows.');
  assert.match(micBanner(both).text, /débranchés ou désactivés dans Windows/);
});

test('installed: the boxes follow the PC whatever the case of the IDs, and nothing is to apply', () => {
  const lower = view({ installed: true, devices: [headset, { ...mv7, id: MV7.toLowerCase(), equipped: true }] });
  for (const shellView of [onMv7(), lower]) {
    const model = micSetupModel(shellView);
    assert.deepEqual(ticked(model).map((id) => id.toLowerCase()), [MV7.toLowerCase()]);
    assert.equal(model.apply.enabled, false);
    assert.equal(model.status, '', 'the list names it');
    assert.deepEqual(actions(model), ['disable', 'uninstall']);
    assert.deepEqual(primary(model), []);
    assert.equal(model.canTest, true);
  }
  // The same set ticked in another case or order is no change.
  assert.equal(micSetupModel(onBoth(), [MV7.toLowerCase(), HEADSET]).apply.enabled, false);
});

test('ticking another microphone adds it, unticking one removes it, in one run each', () => {
  const added = micSetupModel(onMv7(), [MV7, HEADSET]);
  assert.equal(added.apply.enabled, true);
  assert.deepEqual(added.apply.run, { action: 'install', endpoints: [HEADSET, MV7] });
  const removed = micSetupModel(onBoth(), [HEADSET]);
  assert.equal(removed.apply.enabled, true);
  assert.deepEqual(removed.apply.run, { action: 'install', endpoints: [HEADSET] });
  const none = micSetupModel(onBoth(), []);
  assert.equal(none.apply.enabled, true);
  assert.deepEqual(none.apply.run, { action: 'uninstall' }, 'nothing ticked takes it off every microphone');
  const back = micSetupModel(onBoth(), [MV7, HEADSET]);
  assert.equal(back.apply.enabled, false, 'ticking back the PC state leaves nothing to apply');
});

test('a tick on a microphone gone from the list is dropped', () => {
  const model = micSetupModel(onMv7(), [MV7, USB]);
  assert.deepEqual(ticked(model), [MV7]);
  assert.equal(model.apply.enabled, false);
});

test('an unplugged microphone that carries the component is listed, marked and ticked', () => {
  const model = micSetupModel(unplugged());
  const usb = model.devices.find((device) => device.id === USB);
  assert.equal(usb.unplugged, true);
  assert.equal(usb.checked, true);
  assert.match(model.status, /débranché/);
  assert.equal(model.canTest, false, 'no plugged microphone to hear it in');
  assert.deepEqual(micSetupModel(unplugged(), [MV7]).apply.run, { action: 'install', endpoints: [MV7] });
});

test('a microphone Windows took the component from stays ticked and calls for the repair', () => {
  const model = micSetupModel(lostMv7());
  const lost = model.devices.find((device) => device.id === MV7);
  assert.equal(lost.lost, true);
  assert.equal(lost.checked, true, 'it is meant to be equipped');
  assert.equal(model.status, 'Windows a retiré le composant de « Shure MV7 ».', 'the lost microphone alone says why');
  assert.deepEqual(primary(model), ['repair']);
  const withAnother = micSetupModel(lostMv7({ devices: [{ ...headset, equipped: true }, { ...mv7, lost: true }] }));
  assert.equal(withAnother.status, 'Windows a retiré le composant de « Shure MV7 ».');
  assert.equal(model.apply.enabled, false);
  assert.equal(model.canTest, false);
});

test('a repair comes first and the test waits for it', () => {
  const model = micSetupModel(onMv7({ needsRepair: true }));
  assert.deepEqual(primary(model), ['repair']);
  assert.equal(actions(model)[0], 'repair');
  assert.match(model.status, /réparation est nécessaire/);
  assert.equal(model.canTest, false);
});

test('a disabled component offers to enable it, not to test it', () => {
  const model = micSetupModel(onMv7({ disabled: true }));
  assert.deepEqual(actions(model), ['enable', 'uninstall']);
  assert.deepEqual(primary(model), ['enable']);
  assert.match(model.status, /Désactivé/);
  assert.equal(model.canTest, false);
});

test('anything but an object from the shell is still loading, with nothing to show or do', () => {
  for (const shellView of [null, undefined, '', 'ready', 0, 42, true]) {
    const name = `${typeof shellView} ${String(shellView)}`;
    const model = micSetupModel(shellView, [MV7]);
    assert.equal(model.loading, true, `${name} is not the loading state`);
    assert.equal(model.available, false, `${name}: nothing is available while loading`);
    assert.ok(nonEmpty(model.status), `${name}: the loading state says nothing`);
    assert.deepEqual(model.actions, [], `${name}: an action is offered while loading`);
    assert.deepEqual(model.devices, [], `${name}: a microphone is listed while loading`);
    assert.equal(model.apply, null, `${name}: « Appliquer » is offered while loading`);
    assert.equal(model.canTest, false, `${name}: the test sound is offered while loading`);
  }
});

test('every state read from the shell with something wrong has a status, every action a label, and « Tout retirer » is the only danger', () => {
  for (const [name, shellView, picks] of STATES) {
    const model = micSetupModel(shellView, picks);
    assert.equal(model.loading, false, `${name}: a state read from the shell is still loading`);
    assert.equal(typeof model.status, 'string', name);
    assert.equal(nonEmpty(model.status), !QUIET.has(name), `${name}: « ${model.status} »`);
    // P3.4 of the second review: the list names the equipped microphones.
    assert.doesNotMatch(model.status, /Équipé/, name);
    for (const item of model.actions) {
      assert.ok(nonEmpty(item.label), `${name}: « ${item.action} » has no label`);
      assert.equal(item.danger === true, item.action === 'uninstall', `${name}: « ${item.action} » danger is wrong`);
    }
    if (model.apply) {
      assert.equal(model.apply.label, 'Appliquer', name);
      assert.equal(model.apply.primary, model.apply.enabled, `${name}: « Appliquer » stands out only when it applies something`);
    }
  }
});

test('exactly the action that fixes the state is the main one', () => {
  const cases = [
    ['an unreadable state is read again', view({ available: false, unavailableReason: 'status_failed' }), null, ['refresh']],
    ['not installed: nothing until a tick', view(), null, []],
    ['installed and working: nothing to fix', onMv7(), null, []],
    ['a repair needed: repair, not enable', onMv7({ needsRepair: true, disabled: true }), null, ['repair']],
    ['a microphone lost to Windows: repair', lostMv7(), null, ['repair']],
    ['disabled: enable', onMv7({ disabled: true }), null, ['enable']],
    ['a microphone never seen running that records: repair checks it', uncheckedMv7(), null, ['repair']],
    ['a microphone never seen running, unplugged: nothing to check it on', uncheckedUnplugged(), null, []],
    ['a microphone never seen running, disabled: enable first', uncheckedMv7({ disabled: true }), null, ['enable']],
    ['a microphone the component never started on: repair tries again', silentSteam(), null, ['repair']],
    ['the same, disabled: enable first', silentSteam({ disabled: true }), null, ['enable']],
    ['the same again: nothing more to try', silentAgainSteam(), null, []],
  ];
  for (const [name, shellView, picks, expected] of cases) {
    assert.deepEqual(primary(micSetupModel(shellView, picks)), expected, name);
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
    const model = micSetupModel(view({ devices: [entry, mv7] }));
    assert.deepEqual(model.devices.map((device) => device.id), [MV7], `${name} is listed`);
  }
  const none = micSetupModel(view({ devices: malformed }));
  assert.deepEqual(none.devices, []);
  assert.equal(none.apply, null, 'nothing to apply on');
  for (const notAList of [undefined, null, 'Casque', { id: HEADSET, name: 'Casque' }]) {
    assert.deepEqual(micSetupModel(view({ devices: notAList })).devices, [], `${JSON.stringify(notAList)} is listed`);
  }
});

test('endpoint IDs compare without case and never match a missing ID', () => {
  assert.equal(sameEndpoint(MV7, MV7.toLowerCase()), true);
  assert.equal(sameEndpoint(MV7, HEADSET), false);
  assert.equal(sameEndpoint(null, null), false);
  assert.equal(sameEndpoint(undefined, MV7), false);
});

test('the Soundboard tab says when the sounds reach no microphone, with the way to set it', () => {
  const none = micBanner(view());
  assert.match(none.text, /Aucun micro n’a le composant/);
  assert.equal(none.action, 'Régler');
  assert.match(micBanner(view({ installed: true })).text, /Aucun micro n’a le composant/, 'a record on no microphone');
  assert.match(micBanner(view({ orphan: true })).text, /Aucun micro n’a le composant/);
  assert.match(micBanner(lostMv7()).text, /Aucun micro n’a le composant/, 'its only microphone was taken by Windows');
  assert.match(micBanner(onMv7({ needsRepair: true })).text, /réparé/);
  assert.match(micBanner(onMv7({ disabled: true })).text, /désactivé/);
  assert.equal(micBanner(unplugged()).text, 'Le micro équipé, « Micro USB », est débranché : tes sons ne partent pas dans ton micro.');
  for (const banner of [none, micBanner(onMv7({ needsRepair: true })), micBanner(onMv7({ disabled: true })), micBanner(unplugged())]) {
    assert.equal(banner.action, 'Régler');
  }
});

test('no banner while the sounds reach a microphone, while the state loads, or when nothing can be set', () => {
  assert.equal(micBanner(onMv7()), null);
  assert.equal(micBanner(onBoth()), null);
  const onePlugged = view({ installed: true, devices: [headset, { ...mv7, equipped: true }, { id: USB, name: 'Micro USB', equipped: true, unplugged: true }] });
  assert.equal(micBanner(onePlugged), null, 'one equipped microphone plugged in is enough');
  for (const shellView of [null, undefined, 'ready', view({ available: false, unavailableReason: 'windows_only' }), view({ available: false, unavailableReason: 'missing_helper' }), view({ available: false, unavailableReason: 'status_failed' })]) {
    assert.equal(micBanner(shellView), null, JSON.stringify(shellView));
  }
});

test('every action outcome has its toast, failures as errors', () => {
  for (const action of RUN_ACTIONS) {
    const done = runMessage(action, { ok: true });
    assert.equal(done.error, false, action);
    assert.ok(done.text.length > 0, action);
  }
  assert.deepEqual(runMessage('install', { ok: false, reason: 'cancelled' }), {
    text: 'Autorisation refusée : rien n’a changé.',
    result: 'Autorisation refusée : rien n’a changé.',
    notes: [],
    error: true,
  });
  assert.match(runMessage('install', { ok: false, reason: 'services' }).text, /redémarre le PC/);
  assert.match(runMessage('repair', { ok: false, reason: 'registry' }).text, /\(registry\)/, 'an unexpected reason is named');
  assert.equal(runMessage('repair', null).error, true, 'a broken IPC call is a failure');
});

test('a microphone Windows runs no effect on can never be ticked, says why, and is in no run', () => {
  const model = micSetupModel(refusedSteam());
  const refused = model.devices.find((device) => device.id === STEAM);
  assert.equal(refused.checked, false);
  assert.equal(refused.blocked, true, 'its box can be ticked');
  assert.deepEqual(refused.tags, [MIC_TAG_REFUSED]);
  assert.doesNotMatch(model.status, /Steam/, 'the status counts it equipped');
  const picked = micSetupModel(refusedSteam(), [MV7, STEAM]);
  assert.deepEqual(ticked(picked), [MV7], 'a tick on it is kept');
  assert.equal(picked.apply.enabled, false, 'it alone offers « Appliquer »');
  const withHeadset = micSetupModel(refusedSteam(), [HEADSET, STEAM, MV7]);
  assert.deepEqual(withHeadset.apply.run, { action: 'install', endpoints: [HEADSET, MV7] });
  // The shell never says both, but a refused microphone is never equipped
  // nor lost.
  const both = micSetupModel(view({ installed: true, devices: [headset, { ...steam, equipped: true, lost: true }] }));
  assert.deepEqual(ticked(both), []);
  assert.deepEqual(both.devices[1].tags, [MIC_TAG_REFUSED]);
  assert.equal(micBanner(view({ installed: true, devices: [headset, { ...steam, equipped: true }] })).action, 'Régler');
});

test('a microphone the component was never seen running on stays ticked and says so', () => {
  const model = micSetupModel(uncheckedMv7());
  const mv7Listed = model.devices.find((device) => device.id === MV7);
  assert.equal(mv7Listed.checked, true);
  assert.equal(mv7Listed.blocked, false);
  assert.deepEqual(mv7Listed.tags, [MIC_TAG_UNCHECKED]);
  assert.equal(model.apply.enabled, false);
  assert.equal(model.canTest, true, 'it may well run');
  assert.equal(micBanner(uncheckedMv7()), null);
  // P3.2 of the review: « Appliquer » has nothing to apply, « Réparer »
  // checks it, and the status says so.
  assert.equal(actions(model)[0], 'repair');
  assert.match(model.status, /« Shure MV7 » n’a pas encore été vérifié : « Réparer » le vérifiera\./);
  const two = micSetupModel(view({ installed: true, devices: [{ ...headset, equipped: true, unchecked: true }, { ...mv7, equipped: true, unchecked: true }] }));
  assert.match(two.status, /« Casque », « Shure MV7 » n’ont pas encore été vérifiés : « Réparer » les vérifiera\./);
  // Unplugged or disabled, nothing could check it: no « Réparer ».
  for (const offline of [uncheckedUnplugged(), view({ installed: true, devices: [headset, { ...mv7, equipped: true, unchecked: true, disabled: true }] })]) {
    const silent = micSetupModel(offline);
    assert.ok(!actions(silent).includes('repair'), JSON.stringify(actions(silent)));
    assert.doesNotMatch(silent.status, /vérifi/);
  }
  // A repair needed already says « Réparer »: said once.
  const both = micSetupModel(uncheckedMv7({ needsRepair: true }));
  assert.deepEqual(actions(both).filter((action) => action === 'repair'), ['repair']);
  // Only an equipped microphone is checked.
  const notEquipped = micSetupModel(view({ devices: [headset, { ...mv7, unchecked: true }] }));
  assert.deepEqual(notEquipped.devices[1].tags, []);
});

test('a microphone refused without a driver to tie it to says so, and its box stays to try it again', () => {
  const model = micSetupModel(retrySteam());
  const steamListed = model.devices.find((device) => device.id === STEAM);
  assert.deepEqual(steamListed.tags, [MIC_TAG_REFUSED]);
  assert.equal(steamListed.blocked, false, 'it can be ticked');
  assert.equal(steamListed.checked, false);
  assert.equal(steamListed.applied, false, 'not shown above');
  const picked = micSetupModel(retrySteam(), [MV7, STEAM]);
  assert.deepEqual(ticked(picked), [MV7, STEAM]);
  assert.equal(picked.apply.enabled, true);
  assert.deepEqual(picked.apply.run, { action: 'install', endpoints: [MV7, STEAM] });
  // Lasting or not, the shell never says both: the lasting refusal wins.
  const both = micSetupModel(view({ installed: true, devices: [headset, { ...steam, retry: true }] }), [STEAM]);
  assert.equal(both.devices[1].blocked, true);
  assert.deepEqual(ticked(both), []);
  // Equipped, it is no longer refused.
  const equipped = micSetupModel(view({ installed: true, devices: [headset, { ...steam, refused: false, retry: true, equipped: true }] }));
  assert.deepEqual(equipped.devices[1].tags, []);
});

test('the tags of a microphone: the default one first, why it does not record, then the repair, the check, the refusal', () => {
  const tags = [MIC_TAG_DEFAULT, MIC_TAG_LOST, MIC_TAG_UNCHECKED, MIC_TAG_SILENT, MIC_TAG_REFUSED];
  assert.ok(tags.every(nonEmpty));
  assert.equal(new Set(tags).size, tags.length);
  const model = micSetupModel(
    view({
      installed: true,
      devices: [
        { id: USB, name: 'Micro USB', equipped: false, lost: true, unplugged: true },
        { ...mv7, equipped: true, unchecked: true, unplugged: true },
      ],
    }),
  );
  assert.deepEqual(model.devices[0].tags, [model.devices[0].state, MIC_TAG_LOST]);
  assert.deepEqual(model.devices[1].tags, [model.devices[1].state, MIC_TAG_UNCHECKED]);
  assert.ok(nonEmpty(model.devices[0].state));
  assert.deepEqual(micSetupModel(onMv7()).devices.map((device) => device.tags), [[MIC_TAG_DEFAULT], []]);
  const lostDefault = micSetupModel(view({ installed: true, devices: [{ ...headset, lost: true, unplugged: true }] }));
  assert.deepEqual(lostDefault.devices[0].tags, [MIC_TAG_DEFAULT, lostDefault.devices[0].state, MIC_TAG_LOST]);
});

const applied = (model) => model.devices.filter((device) => device.applied).map((device) => device.id);

test('the microphones shown above the others are the ones the component is meant to be on, whatever is ticked', () => {
  const cases = [
    ['not installed', view(), []],
    ['on one microphone', onMv7(), [MV7]],
    ['on two microphones', onBoth(), [HEADSET, MV7]],
    ['on an unplugged microphone', unplugged(), [USB]],
    ['a microphone lost to Windows', lostMv7(), [MV7]],
    ['a microphone refused by Windows', refusedSteam(), [MV7]],
    ['a microphone never seen running', uncheckedMv7(), [MV7]],
    ['a microphone the component never started on', silentSteam(), [STEAM]],
    ['only a microphone refused by Windows', view({ devices: [headset, steam] }), []],
    ['a refused microphone the shell also says equipped', view({ installed: true, devices: [headset, { ...steam, equipped: true, lost: true }] }), []],
  ];
  for (const [name, shellView, expected] of cases) {
    assert.deepEqual(applied(micSetupModel(shellView)), expected, name);
  }
  // A tick moves nothing until it is applied.
  for (const [name, shellView, picks] of STATES) {
    assert.deepEqual(applied(micSetupModel(shellView, picks)), applied(micSetupModel(shellView)), `${name}: a tick moved a microphone`);
  }
  assert.deepEqual(applied(micSetupModel(onMv7(), [HEADSET])), [MV7], 'an untick took a microphone away');
  assert.deepEqual(applied(micSetupModel(view(), [MV7])), [], 'a tick brought a microphone up');
});

test('each step of a change has its own words, never a button\'s nor the section\'s', () => {
  const labels = [MIC_SECTION_TITLE, 'Appliquer', 'Réparer', 'Désactiver', 'Réactiver', 'Tout retirer'];
  for (const action of RUN_ACTIONS) {
    const steps = ['consent', 'applying', 'checking'].map((phase) => progressText(action, phase));
    assert.ok(steps.every(nonEmpty), action);
    assert.equal(new Set(steps).size, 3, `${action}: two steps read alike`);
    for (const step of steps) {
      assert.ok(!labels.some((label) => step.includes(label)), `${action}: « ${step} » repeats a name`);
    }
  }
  assert.notEqual(progressText('install', 'applying'), progressText('uninstall', 'applying'), 'a removal reads as an installation');
  assert.equal(progressText('install', 'applying'), progressText('repair', 'applying'));
  assert.notEqual(progressText('disable', 'applying'), progressText('install', 'applying'), 'a switch reads as an installation');
  assert.notEqual(progressText('uninstall', 'applying'), progressText('disable', 'applying'), 'a removal reads as a switch');
  assert.equal(progressText('install', undefined), progressText('install', 'consent'), 'a run starts at the UAC prompt');
});

test('what the check found is told after an installation or a repair', () => {
  const done = runMessage('install', { ok: true }).text;
  const kept = runMessage('install', { ok: true, view: refusedSteam() }, onMv7({ devices: [headset, { ...mv7, equipped: true }, { ...steam, refused: false }] }));
  assert.equal(kept.error, false, 'the change went through');
  assert.ok(kept.text.includes('« Microphone (Steam Streaming Microphone) »'), kept.text);
  assert.ok(kept.text.endsWith(` ${done}`), 'the microphones that run are not told, after the note');
  const alone = runMessage('install', { ok: true, view: view({ devices: [headset, steam] }) }, view());
  assert.ok(alone.text.includes('Steam'), alone.text);
  assert.ok(!alone.text.includes(done), 'nothing runs, yet the ticked microphones are said to');
  assert.match(alone.text, /comme avant\.$/, 'something follows the note');
  // Nothing found: the plain message, whatever stays equipped.
  assert.equal(runMessage('install', { ok: true, view: view() }, view()).text, done);
  // Refused before the change: nothing new to tell.
  assert.equal(runMessage('install', { ok: true, view: refusedSteam() }, refusedSteam()).text, done);
  const unchecked = runMessage('repair', { ok: true, view: uncheckedMv7() }, onMv7());
  assert.ok(unchecked.text.includes('« Shure MV7 »'), unchecked.text);
  assert.ok(unchecked.text.includes(runMessage('repair', { ok: true }).text));
  assert.notEqual(unchecked.text, kept.text);
  // A removal or a switch checks nothing.
  assert.equal(runMessage('disable', { ok: true, view: uncheckedMv7() }, onMv7()).text, runMessage('disable', { ok: true }).text);
  assert.equal(runMessage('install', { ok: true, view: 'nonsense' }, onMv7()).text, done);
});

test('what the check found agrees with how many microphones it found', () => {
  // The names stand for X: one microphone or several read the same but for
  // the agreement.
  const shape = (text) => text.replace(/« [^»]+ »(, « [^»]+ »)*/g, 'X');
  const one = runMessage('install', { ok: true, view: view({ devices: [headset, mv7, steam] }) }, view()).text;
  const two = runMessage('install', { ok: true, view: view({ devices: [headset, { ...mv7, refused: true }, steam] }) }, view()).text;
  assert.ok(two.includes('« Shure MV7 »') && two.includes('Steam'), two);
  assert.notEqual(shape(one), shape(two), 'one refused microphone reads as several');
  assert.match(one, / il est resté comme avant\.$/, one);
  assert.match(two, / ils sont restés comme avant\.$/, two);
  const lone = runMessage('repair', { ok: true, view: uncheckedMv7() }, onMv7()).text;
  const both = runMessage(
    'repair',
    { ok: true, view: view({ installed: true, devices: [{ ...headset, equipped: true, unchecked: true }, { ...mv7, equipped: true, unchecked: true }] }) },
    view({ installed: true, devices: [{ ...headset, equipped: true }, { ...mv7, equipped: true }] }),
  ).text;
  assert.ok(both.includes('« Casque »') && both.includes('« Shure MV7 »'), both);
  assert.notEqual(shape(lone), shape(both), 'one unchecked microphone reads as several');
  assert.match(lone, / n’a pas pu être vérifié : « Réparer » le vérifiera\./, lone);
  assert.match(both, / n’ont pas pu être vérifiés : « Réparer » les vérifiera\./, both);
  // Unplugged or disabled, it is checked once it records again.
  const away = runMessage('repair', { ok: true, view: uncheckedUnplugged() }, onMv7()).text;
  assert.match(away, /« Shure MV7 » n’a pas pu être vérifié : « Réparer » le vérifiera une fois rebranché\./, away);
  const off = runMessage(
    'repair',
    { ok: true, view: view({ installed: true, devices: [{ ...headset, equipped: true, unchecked: true, disabled: true }, { ...mv7, equipped: true, unchecked: true }] }) },
    onBoth(),
  ).text;
  assert.match(off, /« Shure MV7 » n’a pas pu être vérifié : « Réparer » le vérifiera\./, off);
  assert.match(off, /« Casque » n’a pas pu être vérifié : « Réparer » le vérifiera une fois réactivé dans Windows\./, off);
  // Several away: the agreement, and each state they are in named.
  const away2 = (headsetAway, mv7Away) =>
    runMessage(
      'repair',
      {
        ok: true,
        view: view({
          installed: true,
          devices: [
            { ...headset, equipped: true, unchecked: true, ...headsetAway },
            { ...mv7, equipped: true, unchecked: true, ...mv7Away },
          ],
        }),
      },
      onBoth(),
    ).text;
  const unplugged = away2({ unplugged: true }, { unplugged: true });
  assert.match(unplugged, /« Casque », « Shure MV7 » n’ont pas pu être vérifiés : « Réparer » les vérifiera une fois rebranchés\./, unplugged);
  const disabled = away2({ disabled: true }, { disabled: true });
  assert.match(disabled, /les vérifiera une fois réactivés dans Windows\./, disabled);
  const mixed = away2({ disabled: true }, { unplugged: true });
  assert.match(mixed, /les vérifiera une fois rebranchés ou réactivés dans Windows\./, mixed);
});

// Option C of the second review: beside the button clicked, what the
// change did (`result`); what its check found (`notes`) goes with what is
// wrong, above the list; a toast says both (`text`).
test('what the check found is apart from what the change did', () => {
  const done = runMessage('install', { ok: true });
  assert.deepEqual([done.result, done.notes], [done.text, []]);
  const kept = runMessage('install', { ok: true, view: refusedSteam() }, onMv7({ devices: [headset, { ...mv7, equipped: true }, { ...steam, refused: false }] }));
  assert.equal(kept.result, done.text);
  assert.equal(kept.notes.length, 1);
  assert.ok(kept.notes[0].includes('« Microphone (Steam Streaming Microphone) »'), kept.notes[0]);
  assert.equal(kept.text, `${kept.notes[0]} ${kept.result}`);
  // Nothing runs: nothing done to tell beside the button, the note above.
  const alone = runMessage('install', { ok: true, view: view({ devices: [headset, steam] }) }, view());
  assert.equal(alone.result, null);
  assert.deepEqual(alone.notes, [alone.text]);
  const unchecked = runMessage('repair', { ok: true, view: uncheckedMv7() }, onMv7());
  assert.equal(unchecked.result, runMessage('repair', { ok: true }).text);
  assert.ok(unchecked.notes.every((note) => !note.includes(unchecked.result)), unchecked.text);
  const failed = runMessage('repair', { ok: false, reason: 'services' });
  assert.deepEqual([failed.result, failed.notes], [failed.text, []]);
});

// The coordinator's decision after option C: switching the component off
// or on tells nothing beside its button once done (the line above says
// what it is now); a failure is told there, a toast says it all.
test('switching the component off or on tells nothing beside its button once done, a failure does', () => {
  for (const action of ['disable', 'enable']) {
    const done = runMessage(action, { ok: true });
    assert.equal(done.result, null, action);
    assert.ok(done.text.length > 0, `${action}: no toast`);
    const failed = runMessage(action, { ok: false, reason: 'cancelled' });
    assert.equal(failed.result, failed.text, action);
    assert.equal(failed.error, true);
  }
  for (const action of ['install', 'repair', 'uninstall']) {
    assert.equal(runMessage(action, { ok: true }).result, runMessage(action, { ok: true }).text, action);
  }
});

// The coordinator's decision on the third review of 2026-12-11: a change
// that fails found nothing, what the last one found stays above the list;
// unless the state the failure reports says something new, which then
// shows in its place.
test('a failed change keeps what the last check found, unless the state it reports says something new', () => {
  const { notes } = runMessage('install', { ok: true, view: refusedSteam() }, onMv7({ devices: [headset, { ...mv7, equipped: true }, { ...steam, refused: false }] }));
  assert.equal(notes.length, 1);
  assert.equal(micSetupModel(refusedSteam()).status, '', 'the state says something itself');
  const cancelled = runMessage('disable', { ok: false, reason: 'cancelled', view: refusedSteam() }, refusedSteam(), [], notes);
  assert.deepEqual(cancelled.notes, notes);
  assert.equal(cancelled.text, runMessage('disable', { ok: false, reason: 'cancelled' }).text, 'the toast tells more than the failure');
  assert.equal(cancelled.result, cancelled.text);
  // No state with the failure, or no answer at all: kept too.
  assert.deepEqual(runMessage('disable', { ok: false, reason: 'services' }, refusedSteam(), [], notes).notes, notes);
  assert.deepEqual(runMessage('repair', null, refusedSteam(), [], notes).notes, notes);
  // A state that says nothing new keeps it, one that says nothing at all too.
  const unchecked = uncheckedMv7();
  assert.notEqual(micSetupModel(unchecked).status, '');
  assert.deepEqual(runMessage('repair', { ok: false, reason: 'cancelled', view: uncheckedMv7() }, unchecked, [], notes).notes, notes);
  assert.deepEqual(runMessage('repair', { ok: false, reason: 'cancelled', view: onMv7() }, unchecked, [], notes).notes, notes);
  // The failure reports a new state that says something else: it shows.
  assert.deepEqual(runMessage('repair', { ok: false, reason: 'not_loaded', view: silentSteam() }, refusedSteam(), [], notes).notes, []);
  assert.deepEqual(runMessage('enable', { ok: false, reason: 'cancelled', view: refusedSteam({ disabled: true }) }, refusedSteam(), [], notes).notes, []);
  // A change that succeeds says what its own check found, never the last one's.
  assert.deepEqual(runMessage('disable', { ok: true, view: refusedSteam({ disabled: true }) }, refusedSteam(), [], notes).notes, []);
  assert.deepEqual(runMessage('repair', { ok: true, view: refusedSteam() }, refusedSteam(), [], notes).notes, []);
});

test('a refusal that cannot last is told like a lasting one after the check', () => {
  const told = runMessage('install', { ok: true, view: retrySteam() }, onMv7({ devices: [headset, { ...mv7, equipped: true }, { ...steam, refused: false }] }));
  assert.match(told.text, /Windows n’applique pas d’effets à « Microphone \(Steam Streaming Microphone\) » : il est resté comme avant\./, told.text);
  assert.equal(runMessage('install', { ok: true, view: retrySteam() }, retrySteam()).text, runMessage('install', { ok: true }).text, 'nothing new');
});

test('a run that saw the component on no microphone says so, and promises no repair', () => {
  const failed = runMessage('install', { ok: false, reason: 'not_loaded' });
  assert.equal(failed.error, true);
  assert.match(failed.text, /aucun micro/);
  // P2-1 of the second review: « Réparer » is offered once at most, by the
  // section itself.
  assert.doesNotMatch(failed.text, /Réparer/);
});

test('a microphone the component never started on is labelled, « Réparer » tries it once more, then never again', () => {
  const once = micSetupModel(silentSteam());
  const listed = once.devices.find((device) => device.id === STEAM);
  assert.deepEqual(listed.tags, [MIC_TAG_SILENT]);
  assert.equal(listed.checked, true, 'it stays equipped');
  assert.equal(listed.applied, true, 'shown above');
  assert.equal(listed.unchecked, false, 'checked, and silent');
  assert.deepEqual(primary(once), ['repair']);
  assert.match(once.status, new RegExp(`^Le composant n’a pas démarré sur ${STEAM_NAMED} : « Réparer » essaie encore une fois\\.$`));
  assert.equal(once.canTest, false, 'the chime would reach no application');
  const again = micSetupModel(silentAgainSteam());
  const listedAgain = again.devices.find((device) => device.id === STEAM);
  assert.deepEqual(listedAgain.tags, [MIC_TAG_SILENT]);
  assert.equal(listedAgain.checked, true);
  assert.ok(!actions(again).includes('repair'), 'a repair would only meet the same silence');
  assert.match(again.status, new RegExp(`^Le composant n’a toujours pas démarré sur ${STEAM_NAMED}`));
  assert.doesNotMatch(again.status, /Réparer/);
  assert.equal(again.canTest, false);
  // Unplugged: nothing to try it on; its state says why.
  const away = silentSteam({ devices: [headset, mv7, { ...steam, refused: false, equipped: true, silent: true, unplugged: true }] });
  assert.ok(!actions(micSetupModel(away)).includes('repair'));
  assert.equal(micSetupModel(away).status, 'Le micro équipé est débranché.');
  // A repair needed says « Réparer » once.
  assert.deepEqual(actions(micSetupModel(silentSteam({ needsRepair: true }))).filter((action) => action === 'repair'), ['repair']);
  // Only an equipped microphone is silent.
  const notEquipped = micSetupModel(view({ devices: [headset, { ...mv7, silent: true, silentAgain: true }] }));
  assert.deepEqual(notEquipped.devices[1].tags, []);
  // Beside one that runs, the test sound is offered: it reaches that one.
  const beside = view({ installed: true, devices: [{ ...headset, equipped: true }, { ...steam, refused: false, equipped: true, silent: true }] });
  assert.equal(micSetupModel(beside).canTest, true);
});

test('the Soundboard tab says the sounds reach no microphone when the component started on none of the equipped ones', () => {
  for (const shellView of [silentSteam(), silentAgainSteam()]) {
    assert.deepEqual(micBanner(shellView), {
      text: 'Le composant n’a pas démarré sur « Microphone (Steam Streaming Microphone) » : tes sons ne partent pas dans ton micro.',
      action: 'Régler',
    });
  }
  // Beside an unplugged one, the silence is still the reason.
  const unpluggedToo = view({ installed: true, devices: [{ ...headset, equipped: true, unplugged: true }, { ...steam, refused: false, equipped: true, silent: true }] });
  assert.match(micBanner(unpluggedToo).text, /Le composant n’a pas démarré sur « Microphone/);
  const beside = view({ installed: true, devices: [{ ...headset, equipped: true }, { ...steam, refused: false, equipped: true, silent: true }] });
  assert.equal(micBanner(beside), null, 'another one carries the sounds');
});

test('a disabled component is enabled before anything is checked', () => {
  const model = micSetupModel(uncheckedMv7({ disabled: true }));
  assert.deepEqual(actions(model), ['enable', 'uninstall']);
  assert.equal(model.status, '« Réparer » vérifiera « Shure MV7 » une fois le composant réactivé. Désactivé : tes micros passent sans la soundboard.');
  // Nothing to check: nothing said of « Réparer ».
  assert.equal(micSetupModel(onMv7({ disabled: true })).status, 'Désactivé : tes micros passent sans la soundboard.');
  const silent = micSetupModel(silentSteam({ disabled: true }));
  assert.deepEqual(actions(silent), ['enable', 'uninstall']);
  assert.match(silent.status, new RegExp(`« Réparer » vérifiera ${STEAM_NAMED} une fois le composant réactivé\\.`));
  // Both, in the order of the list.
  const both = micSetupModel(
    view({
      installed: true,
      disabled: true,
      devices: [{ ...headset, equipped: true, unchecked: true }, mv7, { ...steam, refused: false, equipped: true, silent: true }],
    }),
  );
  assert.match(both.status, new RegExp(`« Réparer » vérifiera « Casque », ${STEAM_NAMED} une fois le composant réactivé\\.`));
  // A repair needed is still offered: it checks nothing while disabled.
  assert.ok(actions(micSetupModel(uncheckedMv7({ disabled: true, needsRepair: true }))).includes('repair'));
});

test('a microphone ticked again that Windows still refuses is told after the run', () => {
  const done = runMessage('install', { ok: true }).text;
  for (const id of [STEAM, STEAM.toLowerCase()]) {
    const told = runMessage('install', { ok: true, view: retrySteam() }, retrySteam(), [MV7, id]).text;
    assert.match(told, new RegExp(`^Windows n’applique pas d’effets à ${STEAM_NAMED} : il est resté comme avant\\.`), told);
  }
  const lasting = runMessage('install', { ok: true, view: refusedSteam() }, retrySteam(), [MV7, STEAM]).text;
  assert.match(lasting, /Steam/, lasting);
  assert.equal(runMessage('install', { ok: true, view: retrySteam() }, retrySteam(), [MV7]).text, done, 'not ticked: nothing new');
  assert.equal(runMessage('install', { ok: true, view: retrySteam() }, retrySteam()).text, done);
  // A microphone ticked again and still unchecked is told too.
  const unchecked = runMessage('install', { ok: true, view: uncheckedMv7() }, uncheckedMv7(), [MV7]).text;
  assert.match(unchecked, /« Shure MV7 » n’a pas pu être vérifié/, unchecked);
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

test('the section has a title, the test sound a hint, and the warning names the UAC prompt and the short audio restart', () => {
  assert.ok(nonEmpty(MIC_SECTION_TITLE), 'the section has no title');
  assert.ok(nonEmpty(MIC_TEST_HINT), 'the test sound has no hint');
  // The chime goes to the equipped microphones an application uses, not to
  // the ticks.
  assert.doesNotMatch(MIC_TEST_HINT, /coch/, 'the hint speaks of ticks');
  assert.match(MIC_TEST_HINT, /équipé/);
  assert.match(MIC_TEST_HINT, /application/);
  assert.match(MIC_RESTART_WARNING, /administrateur/, 'the UAC prompt is not announced');
  assert.match(MIC_RESTART_WARNING, /redémarre le son/, 'the audio restart is not announced');
  // Measured on the PC of 2026-12-11: 0.5 s of silence (docs/rust/soundboard-mic.md).
  assert.match(MIC_RESTART_WARNING, /une demi-seconde/, 'the length of the cut is not announced');
});

test('the settings page shows the section after the sound settings and refreshes it on opening', () => {
  const settings = read('web/app/views/settings.js');
  assert.match(settings, /renderSound\(settings\),\s*renderMicSetup\(\),/, 'the section is not after « Son »');
  assert.match(settings, /export function openSettings\(\) \{[\s\S]*?loadMicSetup\(\);[\s\S]*?\n\}/, 'opening the page does not read the state again');
});

test('the section and the banner talk to the shell through its three board commands', () => {
  const section = read('web/app/views/mic-settings.js');
  const shared = read('web/app/core/mic-state.js');
  assert.match(shared, /invoke\('mic_setup_status'/, 'mic_setup_status is not invoked');
  for (const command of ['mic_setup_run', 'mic_test_sound']) {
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
