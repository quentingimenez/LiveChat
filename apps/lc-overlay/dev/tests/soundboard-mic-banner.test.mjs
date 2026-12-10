// Soundboard tab — the microphone banner (views/soundboard.js over a fake
// DOM).
//
// What this file protects: the tab reads the microphone state by itself
// (`mic_setup_status`, even before the settings page was ever opened) and,
// when the sounds reach no microphone (no microphone carries the
// component, it is disabled or needs a repair, or every equipped one is
// unplugged), shows a banner at the top whose « Régler » opens the settings
// on the microphone section; the sounds stay playable meanwhile, the banner
// goes as soon as the state the settings section sets is fine, a
// read-only session sees it too, and an answer that cannot be read is
// asked for once, not at every repaint. The state is read again when the
// window comes back to the front while the tab shows (Windows may have
// changed the microphones meanwhile), and when the shell says Windows changed
// them (`overlay://mic-devices-changed`), one read at a time, and not while
// another tab or page shows; a change asked for during a read is read once
// that read ends (a single read more, however many came) if the tab still
// shows then or the settings section asked too, and a read asked before a
// run answered does not undo that answer. The tab used to say nothing at
// all.
//
// soundboard.js runs for real over helpers/fake-editor-dom.mjs; only the
// shell answers are stand-ins (helpers/soundboard-harness.mjs).

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness } from './helpers/soundboard-harness.mjs';

const MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';
const USB = '{0.0.1.00000000}.{DDDDDDDD-0000-0000-0000-000000000000}';

function micState(changes = {}) {
  return {
    available: true,
    unavailableReason: null,
    bundledVersion: 1,
    installed: false,
    installedVersion: null,
    disabled: false,
    needsRepair: false,
    orphan: false,
    devices: [{ id: MV7, name: 'Shure MV7', default: true, equipped: false, lost: false, unplugged: false }],
    ...changes,
  };
}

const equipped = (changes = {}) =>
  micState({ installed: true, installedVersion: 1, devices: [{ id: MV7, name: 'Shure MV7', default: true, equipped: true, lost: false, unplugged: false }], ...changes });

const harness = await createSoundboardHarness();
after(() => harness.done());
const { shell, view, viewRoot, open, settle, pad } = harness;
const { micView, setMicView } = await import('../../web/app/core/mic-state.js');
const { state } = await import('../../web/app/core/state.js');

const banner = () => viewRoot.querySelector('.sb-mic');

let opened = 0;
view.setMicSettingsOpener(() => {
  opened += 1;
});

beforeEach(() => harness.reset());

test('the tab reads the microphone state itself and says no microphone has the component', async () => {
  shell.answers.set('mic_setup_status', micState());
  await open();
  await harness.settleMany(5);
  assert.equal(
    shell.commands.filter((entry) => entry.name === 'mic_setup_status').length,
    1,
    'the state is not read once'
  );
  assert.ok(banner(), 'no banner without any equipped microphone');
  assert.match(banner().textContent, /Aucun micro n’a le composant/);
  assert.equal(banner().getAttribute('role'), 'status');
  // At the top: right after the head, before the sounds.
  const children = viewRoot.querySelector('.soundboard').children;
  assert.ok(children[0].classList.contains('sb-head'));
  assert.equal(children[1], banner());
});

test('« Régler » opens the settings on the microphone section, and the sounds stay playable', async () => {
  setMicView(micState());
  await open();
  opened = 0;
  banner().querySelector('button').click();
  assert.equal(opened, 1);
  pad('s-bruh').querySelector('.sb-pad-play').click();
  await settle();
  assert.deepEqual(shell.commands.at(-1), { name: 'soundboard_play', payload: { itemId: 's-bruh' } });
});

test('a disabled component, a repair or unplugged microphones get the banner too', async () => {
  const cases = [
    ['disabled', equipped({ disabled: true }), /désactivé/],
    ['a repair', equipped({ needsRepair: true }), /réparé/],
    [
      'unplugged',
      equipped({ devices: [{ id: MV7, name: 'Shure MV7', default: true, equipped: false }, { id: USB, name: 'Micro USB', default: false, equipped: true, unplugged: true }] }),
      /Le micro équipé, « Micro USB », est débranché :/,
    ],
  ];
  await open();
  for (const [name, state, text] of cases) {
    setMicView(state);
    await settle();
    assert.ok(banner(), `${name}: no banner`);
    assert.match(banner().textContent, text, name);
    assert.ok(banner().querySelector('button'), `${name}: no way to set it`);
  }
});

test('the banner goes as soon as a microphone has the component', async () => {
  setMicView(micState());
  await open();
  assert.ok(banner());
  setMicView(equipped());
  await settle();
  assert.equal(banner(), null);
  assert.ok(pad('s-boom'), 'the sounds are still there');
});

test('an answer that cannot be read is read once, not again at every repaint', async () => {
  setMicView(null);
  shell.answers.set('mic_setup_status', null);
  await open();
  await harness.settleMany(20);
  const reads = shell.commands.filter((entry) => entry.name === 'mic_setup_status').length;
  assert.equal(reads, 1, `read ${reads} times`);
  assert.equal(banner(), null, 'nothing to say about an unreadable state');
});

test('an answer that is not a state stands for an unreadable one', async () => {
  setMicView(null);
  // (A string would stand for a refusal of the shell: the harness throws it.)
  shell.answers.set('mic_setup_status', 42);
  await open();
  await harness.settleMany(5);
  assert.deepEqual({ ...micView() }, { available: false, unavailableReason: 'status_failed', devices: [] });
});

test('nothing is said on another system or before the state is known', async () => {
  setMicView({ available: false, unavailableReason: 'windows_only', devices: [] });
  await open();
  assert.equal(banner(), null);
});

test('a read-only session sees the banner too', async () => {
  setMicView(micState());
  await open({ sessionMode: 'invite_read_only' });
  assert.ok(viewRoot.querySelector('.sb-readonly'), 'not a read-only session');
  assert.ok(banner());
});

test('the window back in front reads the state again while the tab shows, one read at a time and one more for what came during it', async () => {
  const reads = () => shell.commands.filter((entry) => entry.name === 'mic_setup_status').length;
  setMicView(equipped());
  shell.answers.set('mic_setup_status', equipped());
  await open();
  assert.equal(banner(), null);
  // Windows takes the component off the microphone while another window is
  // in front.
  shell.answers.set('mic_setup_status', micState({ installed: true, needsRepair: true }));
  const before = reads();
  window.dispatch('focus');
  window.dispatch('focus');
  window.dispatch('focus');
  await harness.settleMany(8);
  assert.equal(reads(), before + 2, 'one read, then a single one for the two during it');
  assert.ok(banner(), 'the banner does not say it');

  state.tab = 'board';
  window.dispatch('focus');
  await harness.settleMany(5);
  assert.equal(reads(), before + 2, 'read while another tab shows');
  state.tab = 'soundboard';

  // The settings page keeps the guild's tab for the way back.
  state.page = 'settings';
  window.dispatch('focus');
  await harness.settleMany(5);
  assert.equal(reads(), before + 2, 'read while the settings page shows');
  state.page = 'guild';
});

test('a change of the microphones Windows signals reads the state again while the tab shows, one read at a time and one more for what came during it', async () => {
  const reads = () => shell.commands.filter((entry) => entry.name === 'mic_setup_status').length;
  setMicView(equipped());
  shell.answers.set('mic_setup_status', equipped());
  await open();
  assert.equal(banner(), null);
  // A driver update takes the component off the microphone.
  shell.answers.set('mic_setup_status', micState({ installed: true, needsRepair: true }));
  const before = reads();
  harness.emit('overlay://mic-devices-changed');
  harness.emit('overlay://mic-devices-changed');
  harness.emit('overlay://mic-devices-changed');
  await harness.settleMany(8);
  assert.equal(reads(), before + 2, 'one read, then a single one for the two during it');
  assert.ok(banner(), 'the banner does not say it');

  state.tab = 'board';
  harness.emit('overlay://mic-devices-changed');
  await harness.settleMany(5);
  assert.equal(reads(), before + 2, 'read while another tab shows');
  state.tab = 'soundboard';

  state.page = 'settings';
  harness.emit('overlay://mic-devices-changed');
  await harness.settleMany(5);
  assert.equal(reads(), before + 2, 'read while the settings page shows');
  state.page = 'guild';
});

test('a change Windows signals during a read is read once that read ends', async () => {
  setMicView(equipped());
  shell.answers.set('mic_setup_status', equipped());
  await open();
  // The read starts before the change, and answers the state before it.
  let answerRead;
  shell.answers.set('mic_setup_status', () => new Promise((resolve) => (answerRead = resolve)));
  window.dispatch('focus');
  await harness.settleMany(2);
  assert.equal(typeof answerRead, 'function', 'the state is not read');
  // A driver update takes the component off the microphone meanwhile.
  shell.answers.set('mic_setup_status', micState({ installed: true, needsRepair: true }));
  harness.emit('overlay://mic-devices-changed');
  await harness.settleMany(2);
  answerRead(equipped());
  await harness.settleMany(8);
  assert.ok(banner(), 'the change during the read is lost');
});

test('a change Windows signals during a read is not read once another tab shows, unless the settings asked too', async () => {
  const reads = () => shell.commands.filter((entry) => entry.name === 'mic_setup_status').length;
  const { loadMicView } = await import('../../web/app/core/mic-state.js');
  setMicView(equipped());
  shell.answers.set('mic_setup_status', equipped());
  await open();
  let answerRead;
  shell.answers.set('mic_setup_status', () => new Promise((resolve) => (answerRead = resolve)));
  window.dispatch('focus');
  await harness.settleMany(2);
  assert.equal(typeof answerRead, 'function', 'the state is not read');
  const before = reads();
  // The change comes during the read, and the user goes to the board before
  // it ends: nothing shows the banner any more.
  harness.emit('overlay://mic-devices-changed');
  await harness.settleMany(2);
  state.tab = 'board';
  shell.answers.set('mic_setup_status', equipped());
  answerRead(equipped());
  await harness.settleMany(8);
  assert.equal(reads(), before, 'read again for a tab that no longer shows');

  // The router shows the tab during a read, and it is left before that
  // read ends.
  state.tab = 'soundboard';
  shell.answers.set('mic_setup_status', () => new Promise((resolve) => (answerRead = resolve)));
  window.dispatch('focus');
  await harness.settleMany(2);
  const shown = reads();
  view.soundboardShown();
  state.tab = 'board';
  shell.answers.set('mic_setup_status', equipped());
  answerRead(equipped());
  await harness.settleMany(8);
  assert.equal(reads(), shown, 'read again for a tab left during the read');

  // The settings section's own reads (`loadMicSetup`) still come once more.
  state.tab = 'soundboard';
  shell.answers.set('mic_setup_status', () => new Promise((resolve) => (answerRead = resolve)));
  window.dispatch('focus');
  await harness.settleMany(2);
  const during = reads();
  harness.emit('overlay://mic-devices-changed');
  loadMicView();
  state.tab = 'board';
  shell.answers.set('mic_setup_status', equipped());
  answerRead(equipped());
  await harness.settleMany(8);
  assert.equal(reads(), during + 1, 'the settings section asked and got no read');
  state.tab = 'soundboard';
});

test('a read asked before a run answered does not undo that answer', async () => {
  setMicView(equipped());
  shell.answers.set('mic_setup_status', equipped());
  await open();
  // The read starts, then the shell answers a run (the settings section)
  // with a newer state before the read comes back with the older one.
  let answerRead;
  shell.answers.set('mic_setup_status', () => new Promise((resolve) => (answerRead = resolve)));
  harness.emit('overlay://mic-devices-changed');
  await harness.settleMany(2);
  assert.equal(typeof answerRead, 'function', 'the state is not read');
  setMicView(micState({ installed: true, needsRepair: true }));
  await harness.settleMany(2);
  assert.ok(banner(), 'the run answer is not shown');
  answerRead(equipped());
  await harness.settleMany(5);
  assert.ok(banner(), 'the older read undid the run answer');
});
