// The microphone part of the « Soundboard » settings section, painted for real
// in a fake DOM: the two modes (« Suivre ma voix » shows the offset to the
// voice, « Fixe » the gain), the dB sliders saved in dB (mute at the first
// position), the voice line read from `soundboard_levels_get` on opening, the
// « Suivre ma voix » mode greyed without the LiveChat microphone, and the live
// level meter, which has no button: it runs while the settings page is shown
// and visible. One `soundboard_meter_start` (it opens the microphone) when the
// page is entered or the window shows again, never from the 50 ms poll of
// `soundboard_levels_get` nor from a repaint; `soundboard_meter_stop` as soon
// as the page is left, the window hidden or the page put away, also when the
// start answers after that; a start whose voice cannot be measured keeps
// polling (the sound bar works) and is not tried again by the polls; the
// LiveChat microphone installed, turned on or off or moved to another
// microphone while it runs starts it again (stop, then start), also when
// Windows changes the microphone the voice is heard on (the state read again
// on `overlay://mic-devices-changed` and on the window's focus while the page
// shows, never elsewhere), but not when the choice stays; and after a change
// of the LiveChat microphone done (it restarts the audio service, killing
// the stream), not after one refused. Also the
// « ▶ Jouer » list of the active guild's sounds, a preview heard in the
// headphones only (`soundboard_preview`, never `soundboard_play`).

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';

import { installFakeSettingsDom } from './helpers/fake-settings-dom.mjs';

// The shell. `deviceSettings` merges every `settings_set` patch, as the shell
// does; `commands` records every other call.
let deviceSettings;
let micView;
let levels;
let meterVoice;
// When set, `soundboard_meter_start` answers only once this promise settles.
let startGate;
// When set, `soundboard_meter_start` fails: a real error of the shell.
let startFails;
// When set, `soundboard_meter_start` answers what the shell does while the
// board is hidden or minimised: nothing opened, `{ voice: 'off_screen' }`.
let startOffScreen;
// When set, `soundboard_meter_stop` answers only once this promise settles.
let stopGate;
// When set, `mic_setup_status` fails (the page then knows nothing of the
// LiveChat microphone).
let micFails;
// The answer of `mic_setup_run` (a change of the LiveChat microphone).
let runAnswer;
const commands = [];
// A microphone the LiveChat component is on, as the shell lists it.
const equippedMic = (id, name) => ({ id, name, default: false, equipped: true, lost: false, unplugged: false });
// The component on `devices`, the voice heard on the first (`voiceEndpoint`,
// the microphone the shell chose for « Suivre ma voix »).
const installedOn = (...devices) => ({ available: true, installed: true, disabled: false, devices, voiceEndpoint: devices[0].id });
const INSTALLED = Object.freeze(installedOn(equippedMic('mic', 'Micro')));

function soundboardBody() {
  const sound = (itemId, position, title) => ({
    itemId,
    categoryId: null,
    position,
    volume: 100,
    accelerator: null,
    item: { title, kind: 'audio', assetId: `a-${itemId}`, durationSec: 2, processing: false, favorite: false },
  });
  return {
    guildId: '111',
    categories: [],
    entries: [sound('s-boom', 0, 'Vine boom'), sound('s-bruh', 1, 'Bruh')],
    limits: { categories: 50 },
  };
}

const { view, byId, emitDocument, emitWindow, emitShell } = installFakeSettingsDom(async (command, args) => {
  if (command === 'plugin:event|listen') {
    return 0;
  }
  if (command === 'settings_get') {
    return deviceSettings;
  }
  if (command === 'settings_set') {
    const patch = args.payload;
    deviceSettings = { ...deviceSettings, soundboard: { ...deviceSettings.soundboard, ...(patch.soundboard || {}) } };
    commands.push({ name: command, payload: patch });
    return { ok: true, settings: deviceSettings };
  }
  if (command === 'guild_api') {
    if (args.payload.path === '/overlay/soundboard') {
      return { ok: true, status: 200, body: soundboardBody() };
    }
    return { ok: true, status: 200, body: {} };
  }
  commands.push({ name: command, payload: args && args.payload });
  switch (command) {
    case 'soundboard_outputs_get':
      return { outputs: [] };
    case 'mic_setup_run':
      return runAnswer;
    case 'mic_setup_status':
      if (micFails) {
        throw 'mic_setup_status: état illisible';
      }
      return micView;
    case 'soundboard_levels_get':
      return levels;
    case 'soundboard_meter_start': {
      const voice = meterVoice;
      if (startGate) {
        await startGate;
      }
      if (startFails) {
        throw 'spawn_blocking: le vu-mètre n’a pas pu démarrer';
      }
      commands.push({ name: 'soundboard_meter_start:answered' });
      return { voice: startOffScreen ? 'off_screen' : voice };
    }
    case 'soundboard_meter_stop':
      if (stopGate) {
        await stopGate;
      }
      commands.push({ name: 'soundboard_meter_stop:answered' });
      return {};
    case 'soundboard_playback_get':
      return { playing: [], mode: 'cut' };
    case 'soundboard_cache_get':
      return { items: {} };
    case 'shortcut_conflicts_get':
      return [];
    default:
      return {};
  }
});

const { state } = await import('../../web/app/core/state.js');
const { renderView } = await import('../../web/app/views/view.js');
const { loadDeviceSettings, openSettings } = await import('../../web/app/views/settings.js');
const { loadMicSetup } = await import('../../web/app/views/mic-settings.js');
const { METER_START_FAILED, MIC_GAIN_RANGE, PREVIEW_NOTE, VOICE_UNKNOWN, VOICE_UNKNOWN_IDLE, gainToSlider, meterVoiceNote } = await import(
  '../../web/app/core/sound-engine.js'
);

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const count = (name) => commands.filter((call) => call.name === name).length;
const saved = (field) =>
  commands.filter((call) => call.name === 'settings_set' && call.payload.soundboard && field in call.payload.soundboard).map((call) => call.payload.soundboard[field]);

// The whole text under a node.
function textOf(node) {
  if (!node || typeof node !== 'object') {
    return '';
  }
  return [node.textContent, ...(node.children || []).map(textOf)].join('');
}

async function fire(id, type, change = {}) {
  const node = byId(id);
  assert.ok(node, `#${id} not painted`);
  Object.assign(node, change);
  await Promise.all((node.listeners[type] || []).map((handler) => handler({ target: node, preventDefault() {} })));
  await wait(0);
}

async function openPage() {
  state.page = 'settings';
  await loadDeviceSettings();
  await loadMicSetup();
  renderView();
  await wait(10);
}

// Leaving the page the way the header and the rail do: the page changes,
// then the view is painted again.
function leavePage() {
  state.page = 'guild';
  renderView();
}

function setVisibility(visibility) {
  document.visibilityState = visibility;
  emitDocument('visibilitychange');
}

const RUNNING = Object.freeze({ running: true, voiceDb: null, soundDb: null, voiceLufs: -24, micGainDb: -6 });

beforeEach(async () => {
  // The meter of the previous test is stopped by leaving the page.
  if (state.page === 'settings') {
    leavePage();
  }
  document.visibilityState = 'visible';
  startGate = null;
  startFails = false;
  startOffScreen = false;
  stopGate = null;
  micFails = false;
  await wait(80);
  deviceSettings = { soundboard: { monitor: false, micMode: 'voice', micOffsetDb: 0, micGainDb: 0, voiceLufs: null } };
  micView = { ...INSTALLED };
  levels = { ...RUNNING };
  meterVoice = 'ok';
  state.guilds = [];
  state.activeGuildId = null;
  commands.length = 0;
  await openPage();
});

test('« Suivre ma voix » shows the offset to the voice and the voice line', async () => {
  assert.equal(byId('settings-soundboard-mic-mode-voice').checked, true);
  assert.equal(byId('settings-soundboard-mic-mode-fixed').checked, false);
  assert.ok(byId('settings-soundboard-mic-offset'), 'no offset slider');
  assert.equal(byId('settings-soundboard-mic-gain'), null, 'the fixed gain shows in voice mode');
  assert.equal(
    textOf(byId('settings-soundboard-voice-status')),
    'Ta voix : −24 LUFS (apprise en parlant) → gain appliqué −6 dB',
    'the voice line is not read from the shell on opening',
  );
});

test('the offset slider saves dB as they are, with no mute', async () => {
  const slider = byId('settings-soundboard-mic-offset');
  assert.equal(slider.attributes.min, '-20');
  assert.equal(slider.attributes.max, '12');
  await fire('settings-soundboard-mic-offset', 'input', { value: '-20' });
  await wait(300);
  assert.deepEqual(saved('micOffsetDb'), [-20]);
});

test('« Fixe » shows the gain, saved in dB, the first position muting', async () => {
  await fire('settings-soundboard-mic-mode-fixed', 'change', { checked: true });
  assert.deepEqual(saved('micMode'), ['fixed']);
  assert.ok(byId('settings-soundboard-mic-gain'), 'the gain is not shown without a reload');
  assert.equal(byId('settings-soundboard-mic-offset'), null, 'the offset stays in fixed mode');
  const slider = byId('settings-soundboard-mic-gain');
  assert.equal(slider.attributes.min, '0');
  assert.equal(slider.attributes.max, String(MIC_GAIN_RANGE.max - MIC_GAIN_RANGE.min + 1));
  assert.equal(slider.value, String(gainToSlider(0, MIC_GAIN_RANGE)), '0 dB is not where the slider sits');
  await fire('settings-soundboard-mic-gain', 'input', { value: '0' });
  await wait(300);
  await fire('settings-soundboard-mic-gain', 'input', { value: '1' });
  await wait(300);
  assert.deepEqual(saved('micGainDb'), [null, MIC_GAIN_RANGE.min]);

  await fire('settings-soundboard-mic-mode-voice', 'change', { checked: true });
  assert.deepEqual(saved('micMode'), ['fixed', 'voice']);
  assert.ok(byId('settings-soundboard-mic-offset'), 'back in voice mode: the offset');
});

test('the headphones volume is a dB slider too', async () => {
  deviceSettings = { soundboard: { ...deviceSettings.soundboard, monitor: true, monitorGainDb: null } };
  await openPage();
  const slider = byId('settings-soundboard-monitor-volume');
  assert.equal(slider.value, '0', 'muted headphones are not at the first position');
  await fire('settings-soundboard-monitor-volume', 'input', { value: '41' });
  await wait(300);
  assert.deepEqual(saved('monitorGainDb'), [0]);
});

test('without the LiveChat microphone, « Suivre ma voix » is greyed and says why', async () => {
  micView = { available: true, installed: false, devices: [] };
  await openPage();
  assert.equal(byId('settings-soundboard-mic-mode-voice').disabled, true);
  assert.equal(byId('settings-soundboard-mic-mode-fixed').disabled, false);
  assert.match(textOf(byId('settings-soundboard-voice-status')), /non installé.*« Micro \(soundboard\) »/);

  micView = { ...INSTALLED, disabled: true };
  await openPage();
  assert.equal(byId('settings-soundboard-mic-mode-voice').disabled, true);
  assert.match(textOf(byId('settings-soundboard-voice-status')), /désactivé.*« Micro \(soundboard\) »/);

  micView = { ...INSTALLED };
  await openPage();
  assert.equal(byId('settings-soundboard-mic-mode-voice').disabled, false);
});

test('the meter has no button: no « Tester mes niveaux » nor « Arrêter »', () => {
  assert.equal(byId('settings-soundboard-meter'), null, 'the meter button is still painted');
  const panel = view.querySelector('.settings-meter-panel');
  assert.ok(panel, 'no meter panel');
  assert.equal(panel.querySelectorAll('button').length, 0, 'a button in the meter panel');
  assert.doesNotMatch(textOf(panel), /Tester mes niveaux|Arrêter|Ouverture du micro/);
  assert.doesNotMatch(textOf(view), /Tester mes niveaux/);
});

test('entering the settings page starts the meter once, repaints do not start it again', async () => {
  assert.equal(count('soundboard_meter_start'), 1, 'the meter does not start on entering the page');
  renderView();
  renderView();
  await loadDeviceSettings();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 1, 'a repaint starts the meter again');
});

test('50 polls of the levels never call soundboard_meter_start', async () => {
  levels = { ...RUNNING, voiceDb: -30, soundDb: -12 };
  const deadline = Date.now() + 6000;
  while (count('soundboard_levels_get') < 50 && Date.now() < deadline) {
    await wait(50);
  }
  assert.ok(count('soundboard_levels_get') >= 50, `${count('soundboard_levels_get')} polls in 6 s`);
  assert.equal(count('soundboard_meter_start'), 1, 'a poll starts the meter again');
  assert.equal(byId('settings-soundboard-meter-voice').style.width, '50%');
  assert.equal(byId('settings-soundboard-meter-sound').style.width, '80%');
  assert.equal(textOf(byId('settings-soundboard-meter-voice-db')), '−30 dB');
  assert.equal(textOf(byId('settings-soundboard-meter-sound-db')), '−12 dB');
});

test('leaving the page stops the meter at once, before any poll', async () => {
  await wait(100);
  assert.equal(count('soundboard_meter_stop'), 0);
  leavePage();
  await wait(0);
  assert.equal(count('soundboard_meter_stop'), 1, 'the microphone stays open after leaving');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling after leaving');
  assert.equal(count('soundboard_meter_stop'), 1, 'stopped twice');
});

test('the window hidden stops the meter, shown again restarts it once', async () => {
  await wait(60);
  setVisibility('hidden');
  await wait(0);
  assert.equal(count('soundboard_meter_stop'), 1, 'the microphone stays open behind a hidden window');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '', 'a note is left under a stopped meter');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling while hidden');
  assert.equal(count('soundboard_meter_start'), 1, 'started while hidden');

  setVisibility('visible');
  setVisibility('visible');
  await wait(100);
  assert.equal(count('soundboard_meter_start'), 2, 'shown again: not started exactly once more');
  assert.ok(count('soundboard_levels_get') > polls, 'not polling again once shown');
});

test('the window shown again elsewhere than the settings page starts nothing', async () => {
  leavePage();
  setVisibility('hidden');
  setVisibility('visible');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 1);
});

test('the page put away (pagehide) stops the meter and its polling', async () => {
  await wait(60);
  emitWindow('pagehide', { persisted: false });
  await wait(0);
  assert.equal(count('soundboard_meter_stop'), 1, 'the microphone stays open');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling');
});

for (const [name, away] of [
  ['the page left', leavePage],
  ['the window hidden', () => setVisibility('hidden')],
]) {
  test(`a start answering after ${name} closes the microphone again`, async () => {
    leavePage();
    await wait(60);
    let open;
    startGate = new Promise((resolve) => {
      open = resolve;
    });
    commands.length = 0;
    await openPage();
    assert.equal(count('soundboard_meter_start'), 1);
    away();
    await wait(0);
    open();
    await wait(20);
    const answered = commands.findIndex((call) => call.name === 'soundboard_meter_start:answered');
    const stopped = commands.findLastIndex((call) => call.name === 'soundboard_meter_stop');
    assert.ok(answered >= 0, 'the start never answered');
    assert.ok(stopped > answered, 'no soundboard_meter_stop after the late start answer');
    await wait(150);
    assert.equal(count('soundboard_levels_get'), 0, 'polling after a late start answer');
  });
}

test('back on the page before the start answers, the meter runs and stays open', async () => {
  leavePage();
  await wait(60);
  let open;
  startGate = new Promise((resolve) => {
    open = resolve;
  });
  commands.length = 0;
  await openPage();
  leavePage();
  await openPage();
  startGate = null;
  open();
  await wait(150);
  assert.equal(count('soundboard_meter_stop'), 0, 'the microphone is closed though the page is shown');
  assert.ok(count('soundboard_levels_get') >= 2, 'not polling once back on the page');
});

test('the note says why the voice is not measured as soon as the start answers, no repaint needed', async () => {
  leavePage();
  await wait(60);
  let open;
  startGate = new Promise((resolve) => {
    open = resolve;
  });
  meterVoice = 'apo_disabled';
  await openPage();
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '');
  open();
  await wait(5);
  assert.equal(textOf(byId('settings-soundboard-meter-note')), meterVoiceNote('apo_disabled'));
});

test('a failed start says so under the meter, polls nothing and is not tried again', async () => {
  leavePage();
  await wait(60);
  startFails = true;
  commands.length = 0;
  await openPage();
  await wait(60);
  const reads = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_meter_start'), 1, 'the failed start is tried again');
  assert.equal(count('soundboard_levels_get'), reads, 'polling without a meter');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), METER_START_FAILED);
  // The focus and the window shown again retry it: the note asks for nothing.
  assert.doesNotMatch(METER_START_FAILED, /reviens|page|réessaie/i);
  renderView();
  assert.equal(textOf(byId('settings-soundboard-meter-note')), METER_START_FAILED, 'a repaint drops the note');

  startFails = false;
  setVisibility('hidden');
  setVisibility('visible');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'shown again: not tried again');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '', 'the failure is still said once started');
});

test('the page changed without a paint of the view: the next poll stops the meter', async () => {
  await wait(60);
  state.page = 'guild';
  await wait(120);
  assert.equal(count('soundboard_meter_stop'), 1, 'the microphone stays open');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling');
});

for (const voice of ['apo_missing', 'apo_disabled', 'mic_failed']) {
  test(`a start answering ${voice} keeps polling, says why and is not tried again`, async () => {
    leavePage();
    await wait(60);
    meterVoice = voice;
    levels = { ...RUNNING, voiceDb: null, soundDb: -12, voiceLufs: null, micGainDb: 0 };
    commands.length = 0;
    await openPage();
    await wait(300);
    assert.equal(count('soundboard_meter_start'), 1, 'the polls try the start again');
    assert.ok(count('soundboard_levels_get') >= 3, `${count('soundboard_levels_get')} polls`);
    assert.equal(textOf(byId('settings-soundboard-meter-sound-db')), '−12 dB', 'the sound bar does not move');
    assert.match(textOf(byId('settings-soundboard-meter-note')), /micro/i, 'the note does not say why');
  });
}

test('the meter stops polling once the shell has stopped it', async () => {
  await wait(100);
  const page = view.children[0];
  levels = { ...levels, running: false };
  await wait(100);
  assert.equal(view.children[0], page, 'the end of the meter repaints the whole page');
  assert.equal(textOf(byId('settings-soundboard-meter-voice-db')), '—', 'the bars are not emptied');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling after the shell stopped');
  assert.equal(count('soundboard_meter_start'), 1, 'a poll starts the meter again');
  renderView();
  renderView();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 1, 'a repaint starts the meter the shell ended');
});

// The shell ends the meter while the board is hidden or minimised, and
// WebView2 may not say so (no `visibilitychange` on a minimise): the window's
// focus brings it back.
async function shellEndsMeter() {
  await wait(60);
  levels = { ...RUNNING, running: false };
  await wait(100);
  const polls = count('soundboard_levels_get');
  await wait(100);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling after the shell ended the meter');
  levels = { ...RUNNING };
}

test('the shell ended the meter: the window focused starts it exactly once', async () => {
  await shellEndsMeter();
  emitWindow('focus');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'the focus does not start the meter again once');
  assert.ok(count('soundboard_levels_get') > 0);
  const polls = count('soundboard_levels_get');
  await wait(100);
  assert.ok(count('soundboard_levels_get') > polls, 'not polling once restarted');
  emitWindow('focus');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'a second focus starts it again');
});

test('the window focused with the meter running starts nothing', async () => {
  await wait(60);
  emitWindow('focus');
  emitWindow('focus');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 1);
  assert.equal(count('soundboard_meter_stop'), 0);
});

test('the window focused elsewhere than the settings page starts nothing', async () => {
  await shellEndsMeter();
  leavePage();
  emitWindow('focus');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 1);
});

test('the shell ended the meter: the window shown again starts it once', async () => {
  await shellEndsMeter();
  setVisibility('visible');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2);
});

test('the shell ended the meter, the page left and entered without a paint: the entry starts it', async () => {
  await shellEndsMeter();
  state.page = 'guild';
  openSettings();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'the entry does not start the meter');
});

test('a start answered off_screen says nothing, polls nothing, and the focus starts it again once', async () => {
  leavePage();
  await wait(60);
  startOffScreen = true;
  commands.length = 0;
  await openPage();
  await wait(60);
  const reads = count('soundboard_levels_get');
  await wait(200);
  assert.equal(count('soundboard_meter_start'), 1, 'retried without a focus');
  assert.equal(count('soundboard_levels_get'), reads, 'polling a meter the shell did not start');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '', 'off screen is said as a failure');
  assert.equal(count('soundboard_meter_stop'), 0, 'a stop for a meter that never opened');
  startOffScreen = false;
  emitWindow('focus');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'the focus does not start the meter again once');
  const polls = count('soundboard_levels_get');
  await wait(100);
  assert.ok(count('soundboard_levels_get') > polls, 'not polling once started');
  emitWindow('focus');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'a focus with the meter running starts it again');
});

test('a start answered off_screen: the window shown again starts it once', async () => {
  leavePage();
  await wait(60);
  startOffScreen = true;
  commands.length = 0;
  await openPage();
  await wait(60);
  startOffScreen = false;
  setVisibility('visible');
  setVisibility('visible');
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2);
});

// A leave and a quick return: the shell runs a stop and a start side by side,
// so a stop that lands last would close the meter the page just started.
test('a start waits until the shell has the stop sent before it', async () => {
  await wait(60);
  let release;
  stopGate = new Promise((resolve) => {
    release = resolve;
  });
  leavePage();
  assert.equal(count('soundboard_meter_stop'), 1);
  state.page = 'settings';
  renderView();
  await wait(30);
  assert.equal(count('soundboard_meter_start'), 1, 'the start crosses the stop still in flight');
  release();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2, 'no start once the stop is done');
  const order = commands.map((call) => call.name);
  assert.ok(order.indexOf('soundboard_meter_stop:answered') < order.lastIndexOf('soundboard_meter_start'));
  const polls = count('soundboard_levels_get');
  await wait(100);
  assert.ok(count('soundboard_levels_get') > polls, 'not polling once started');
});

test('a start waits for the stop sent after a late start answer too', async () => {
  leavePage();
  await wait(60);
  commands.length = 0;
  let open;
  startGate = new Promise((resolve) => {
    open = resolve;
  });
  await openPage();
  leavePage();
  let release;
  stopGate = new Promise((resolve) => {
    release = resolve;
  });
  open();
  await wait(10);
  assert.equal(count('soundboard_meter_stop'), 1, 'the late answer sends no stop');
  startGate = null;
  state.page = 'settings';
  renderView();
  await wait(30);
  assert.equal(count('soundboard_meter_start'), 1, 'the start crosses the late stop still in flight');
  release();
  await wait(60);
  assert.equal(count('soundboard_meter_start'), 2);
});

// The page shows the state of the last visit until it has read it again: a
// change since then is no change under the meter.
test('the LiveChat microphone changed since the last visit: the entry starts the meter once', async () => {
  await wait(60);
  leavePage();
  await wait(60);
  micView = { available: true, installed: false, devices: [] };
  meterVoice = 'apo_missing';
  commands.length = 0;
  state.page = 'guild';
  openSettings();
  await wait(120);
  assert.equal(count('soundboard_meter_start'), 1, 'the state read again starts the meter again');
  assert.equal(count('soundboard_meter_stop'), 0);
  assert.equal(textOf(byId('settings-soundboard-meter-note')), meterVoiceNote('apo_missing'));
});

// The LiveChat microphone changes under a running meter: `mic_setup_run`
// gives the new state, or the page reads it again (`loadMicSetup`).
test('the LiveChat microphone installed while the meter runs starts it again, the voice measured', async () => {
  leavePage();
  await wait(60);
  micView = { available: true, installed: false, devices: [] };
  meterVoice = 'apo_missing';
  commands.length = 0;
  state.page = 'guild';
  openSettings();
  await wait(120);
  assert.equal(textOf(byId('settings-soundboard-meter-note')), meterVoiceNote('apo_missing'));
  micView = { ...INSTALLED };
  meterVoice = 'ok';
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_stop'), 1, 'the meter is not stopped first');
  assert.equal(count('soundboard_meter_start'), 2, 'the meter is not started again');
  const order = commands.map((call) => call.name);
  assert.ok(order.indexOf('soundboard_meter_stop:answered') < order.lastIndexOf('soundboard_meter_start'), 'started before the stop was done');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '', 'the note still says the microphone is missing');
  const polls = count('soundboard_levels_get');
  await wait(100);
  assert.ok(count('soundboard_levels_get') > polls, 'not polling once started again');
});

test('the LiveChat microphone turned off, or moved, while the meter runs starts it again', async () => {
  await wait(60);
  micView = { ...INSTALLED, disabled: true };
  meterVoice = 'apo_disabled';
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_start'), 2, 'turned off: not started again');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), meterVoiceNote('apo_disabled'));
  micView = installedOn(equippedMic('other-mic', 'Autre micro'));
  meterVoice = 'ok';
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_start'), 3, 'turned on elsewhere: not started again');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '');
  micView = installedOn(equippedMic('mic', 'Micro'));
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_start'), 4, 'moved back: not started again');
});

// Windows may change the microphone « Suivre ma voix » listens to while the
// page shows (another one made the default, the one heard unplugged): the
// page reads the state again when the shell says Windows changed the
// microphones, or when the window comes back to the front, and the meter
// starts again on the microphone the shell chose (`voiceEndpoint`).
const BOTH = [equippedMic('mic', 'Micro'), equippedMic('other-mic', 'Autre micro')];

test('Windows changing the microphone the voice is heard on starts the meter again', async () => {
  await wait(60);
  const reads = count('mic_setup_status');
  micView = { ...installedOn(...BOTH), voiceEndpoint: 'other-mic' };
  emitShell('overlay://mic-devices-changed');
  await wait(80);
  assert.equal(count('mic_setup_status'), reads + 1, 'the state is not read again');
  assert.equal(count('soundboard_meter_stop'), 1, 'the meter is not stopped first');
  assert.equal(count('soundboard_meter_start'), 2, 'the meter is not started again');
  const order = commands.map((call) => call.name);
  assert.ok(order.indexOf('soundboard_meter_stop:answered') < order.lastIndexOf('soundboard_meter_start'), 'started before the stop was done');
  // Changed back while the window was elsewhere: its focus reads it.
  micView = installedOn(...BOTH);
  emitWindow('focus');
  await wait(80);
  assert.equal(count('mic_setup_status'), reads + 2, 'the focus does not read the state again');
  assert.equal(count('soundboard_meter_stop'), 2);
  assert.equal(count('soundboard_meter_start'), 3, 'the focus does not start the meter on the new choice');
});

test('microphones changed under the same choice start nothing', async () => {
  await wait(60);
  const reads = count('mic_setup_status');
  // Another microphone plugged in, and equipped: the voice stays on `mic`.
  micView = installedOn(...BOTH);
  emitShell('overlay://mic-devices-changed');
  await wait(80);
  emitWindow('focus');
  await wait(80);
  assert.equal(count('mic_setup_status'), reads + 2);
  assert.equal(count('soundboard_meter_start'), 1, 'the same choice starts the meter again');
  assert.equal(count('soundboard_meter_stop'), 0);
});

// The first node under the view that `match` accepts.
function findNode(match, node = view) {
  for (const child of node.children || []) {
    if (child && typeof child === 'object') {
      if (match(child)) {
        return child;
      }
      const found = findNode(match, child);
      if (found) {
        return found;
      }
    }
  }
  return null;
}

async function dispatch(node, type) {
  assert.ok(node, `no node for ${type}`);
  await Promise.all((node.listeners[type] || []).map((handler) => handler({ target: node, preventDefault() {} })));
  await wait(0);
}

// Ticks a microphone of « Micro (soundboard) », then « Appliquer »: the
// shell answers `runAnswer`.
async function applyTicks(id, checked) {
  const box = findNode((node) => node.attributes['data-mic-device'] === id);
  assert.ok(box, `no box for ${id}`);
  box.checked = checked;
  await dispatch(box, 'change');
  await dispatch(
    findNode((node) => 'data-mic-apply' in node.attributes),
    'click',
  );
  await wait(80);
}

// A change of the LiveChat microphone restarts the audio service, which
// kills the stream the meter holds open: a change done starts the meter
// again, even when the microphone it follows stays the same (another one
// equipped, a repair); a change refused (UAC) changed nothing and starts
// nothing.
test('a microphone change done starts the meter again, a refused one does not', async () => {
  const other = { ...equippedMic('other-mic', 'Autre micro'), equipped: false };
  micView = installedOn(equippedMic('mic', 'Micro'), other);
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_start'), 1, 'the same choice started the meter again');
  runAnswer = { ok: true, view: installedOn(...BOTH) };
  await applyTicks('other-mic', true);
  assert.equal(count('mic_setup_run'), 1, 'the change is not sent');
  assert.equal(count('soundboard_meter_stop'), 1, 'the meter is not stopped after the change');
  assert.equal(count('soundboard_meter_start'), 2, 'the meter is not started again after the change');
  const order = commands.map((call) => call.name);
  assert.ok(order.indexOf('mic_setup_run') < order.lastIndexOf('soundboard_meter_start'), 'started before the change ended');
  runAnswer = { ok: false, reason: 'cancelled', view: installedOn(...BOTH) };
  await applyTicks('other-mic', false);
  assert.equal(count('mic_setup_run'), 2, 'the refused change is not sent');
  assert.equal(count('soundboard_meter_start'), 2, 'a refused change started the meter again');
  assert.equal(count('soundboard_meter_stop'), 1);
});

test('a microphone change elsewhere than the settings page reads nothing for it', async () => {
  await wait(60);
  leavePage();
  await wait(60);
  commands.length = 0;
  micView = { ...installedOn(...BOTH), voiceEndpoint: 'other-mic' };
  emitShell('overlay://mic-devices-changed');
  emitWindow('focus');
  await wait(80);
  assert.equal(count('mic_setup_status'), 0, 'read away from the page');
  assert.equal(count('soundboard_meter_start'), 0);
});

test('the same microphone state read again, or read only once the meter ran, starts nothing', async () => {
  await wait(60);
  await loadMicSetup();
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_start'), 1, 'an unchanged state starts the meter again');
  assert.equal(count('soundboard_meter_stop'), 0);
  // A state that cannot be read is no change either.
  micFails = true;
  await loadMicSetup();
  await wait(80);
  micFails = false;
  assert.equal(count('soundboard_meter_start'), 1, 'an unreadable state starts the meter again');
  assert.equal(count('soundboard_meter_stop'), 0);
  // The state could not be read when the meter started: learning it later is
  // no change.
  leavePage();
  await wait(60);
  micFails = true;
  commands.length = 0;
  state.page = 'guild';
  openSettings();
  await wait(120);
  assert.equal(count('soundboard_meter_start'), 1);
  micFails = false;
  await loadMicSetup();
  await wait(80);
  assert.equal(count('soundboard_meter_start'), 1, 'a state learned late starts the meter again');
  assert.equal(count('soundboard_meter_stop'), 0);
});

// A meter the shell refused waits for the window's focus, its showing again
// or an entry: a microphone change is none of these.
test('a meter that could not start is not started again by a microphone change', async () => {
  leavePage();
  await wait(60);
  startFails = true;
  commands.length = 0;
  state.page = 'guild';
  openSettings();
  await wait(120);
  assert.equal(count('soundboard_meter_start'), 1);
  startFails = false;
  micView = { ...INSTALLED, disabled: true };
  await loadMicSetup();
  await wait(120);
  assert.equal(count('soundboard_meter_start'), 1, 'a microphone change starts a refused meter');
});

// A change during a start is seen by the first poll after it, with no paint
// then: the meter starts again, and that poll asks for no levels once it
// stopped the meter (the stopped meter's answer, `running: false`, would end
// the new one).
test('a microphone change during a start starts the meter again from the next poll', async (t) => {
  await wait(60);
  commands.length = 0;
  let open;
  startGate = new Promise((resolve) => {
    open = resolve;
  });
  t.after(() => open());
  micView = { ...INSTALLED, disabled: true };
  meterVoice = 'apo_disabled';
  await loadMicSetup();
  await wait(30);
  assert.equal(count('soundboard_meter_stop'), 1);
  assert.equal(count('soundboard_meter_start'), 1, 'turned off: not started again');
  // Moved while that start waits: the paint finds the meter starting.
  micView = installedOn(equippedMic('other-mic', 'Autre micro'));
  meterVoice = 'ok';
  await loadMicSetup();
  await wait(30);
  assert.equal(count('soundboard_meter_start'), 1, 'started during a start');
  commands.length = 0;
  startGate = null;
  open();
  await wait(120);
  assert.equal(count('soundboard_meter_stop'), 1, 'the move is not seen once started');
  assert.equal(count('soundboard_meter_start'), 1);
  const order = commands.map((call) => call.name);
  const stop = order.indexOf('soundboard_meter_stop');
  const answered = order.indexOf('soundboard_meter_start:answered', stop);
  assert.ok(answered > stop, 'not started again after the stop');
  assert.ok(!order.slice(stop, answered).includes('soundboard_levels_get'), 'levels asked once the meter was stopped');
  assert.equal(textOf(byId('settings-soundboard-meter-note')), '');
});

test('the voice line says the page listens only while the meter hears the microphone', async () => {
  leavePage();
  await wait(60);
  levels = { ...RUNNING, voiceLufs: null, micGainDb: 0 };
  await openPage();
  await wait(60);
  assert.equal(textOf(byId('settings-soundboard-voice-status')), VOICE_UNKNOWN);

  leavePage();
  await wait(60);
  meterVoice = 'mic_failed';
  await openPage();
  await wait(60);
  assert.equal(textOf(byId('settings-soundboard-voice-status')), VOICE_UNKNOWN_IDLE, 'an unmeasured voice: the page claims to listen');

  leavePage();
  await wait(60);
  meterVoice = 'ok';
  startFails = true;
  await openPage();
  await wait(60);
  assert.equal(textOf(byId('settings-soundboard-voice-status')), VOICE_UNKNOWN_IDLE, 'a failed start: the page claims to listen');
  renderView();
  assert.equal(textOf(byId('settings-soundboard-voice-status')), VOICE_UNKNOWN_IDLE, 'a repaint: the page claims to listen');

  startFails = false;
  emitWindow('focus');
  await wait(60);
  assert.equal(textOf(byId('settings-soundboard-voice-status')), VOICE_UNKNOWN, 'started again: the page does not ask to speak');
});

test('the voice line is written only when its text changes', async () => {
  levels = { ...RUNNING, voiceDb: -20, soundDb: -20 };
  await wait(60);
  const line = byId('settings-soundboard-voice-status');
  const real = line.replaceChildren.bind(line);
  let writes = 0;
  line.replaceChildren = (...nodes) => {
    writes += 1;
    real(...nodes);
  };
  await wait(200);
  assert.ok(count('soundboard_levels_get') >= 3);
  assert.equal(writes, 0, 'the same voice line is written again on every poll');
  levels = { ...levels, micGainDb: -4 };
  await wait(100);
  assert.equal(writes, 1, 'a new gain is not written');
  assert.match(textOf(line), /gain appliqué −4 dB/);
});

test('a visible window leaves the meter running', async () => {
  emitDocument('visibilitychange');
  await wait(100);
  assert.equal(count('soundboard_meter_stop'), 0);
  assert.equal(count('soundboard_meter_start'), 1);
});

test('« ▶ Jouer » previews a sound of the active guild, never plays it', async () => {
  assert.equal(byId('settings-soundboard-play'), null, 'no guild: no sound to play');
  state.guilds = [
    {
      membership: { guildId: '111', guildName: 'Les Sardines', role: 'member', guestMode: false, muted: false },
      connection: { status: 'connected', sessionMode: 'normal' },
    },
  ];
  state.activeGuildId = '111';
  renderView();
  await wait(20);
  const select = byId('settings-soundboard-play-sound');
  assert.ok(select, 'the sounds are not listed once loaded');
  assert.deepEqual(
    select.children.map((option) => [option.value, textOf(option)]),
    [
      ['s-boom', 'Vine boom'],
      ['s-bruh', 'Bruh'],
    ],
  );
  assert.equal(textOf(byId('settings-soundboard-play')), '▶ Jouer');
  assert.equal(PREVIEW_NOTE, 'Le son de test ne part que dans ton casque ; la barre montre son niveau dans le micro.');
  const note = byId('settings-soundboard-play-box').querySelector('.settings-meter-play-note');
  assert.ok(note, 'no note under the picker');
  assert.equal(note.tagName, 'P');
  assert.ok(note.classList.contains('settings-hint'), 'the note is not a hint');
  assert.equal(textOf(note), PREVIEW_NOTE);
  await fire('settings-soundboard-play-sound', 'change', { value: 's-bruh' });
  await fire('settings-soundboard-play', 'click');
  assert.deepEqual(
    commands.filter((call) => call.name === 'soundboard_preview').map((call) => call.payload),
    [{ itemId: 's-bruh' }],
  );
  assert.equal(count('soundboard_play'), 0, 'the test sound goes to the microphone');
});
