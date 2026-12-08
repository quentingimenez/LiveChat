// The microphone part of the « Soundboard » settings section, painted for real
// in a fake DOM: the two modes (« Suivre ma voix » shows the offset to the
// voice, « Fixe » the gain), the dB sliders saved in dB (mute at the first
// position), the voice line read from `soundboard_levels_get` on opening, the
// « Suivre ma voix » mode greyed without the LiveChat microphone, and the live
// level meter: started only by the user's click (`soundboard_meter_start`
// opens the microphone), then polled through `soundboard_levels_get` while it
// runs, stopped by « Arrêter », by the shell (`running: false`) and by leaving
// the page (`soundboard_meter_stop`). Also the « Jouer » list of the active
// guild's sounds, to compare levels without leaving the page.

import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';

import { installFakeSettingsDom } from './helpers/fake-settings-dom.mjs';

// The shell. `deviceSettings` merges every `settings_set` patch, as the shell
// does; `commands` records every other call.
let deviceSettings;
let micView;
let levels;
let meterVoice;
const commands = [];
const INSTALLED = Object.freeze({ available: true, installed: true, disabled: false, endpoint: 'mic', endpointName: 'Micro', devices: [] });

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

const { view, byId, emitDocument, emitWindow } = installFakeSettingsDom(async (command, args) => {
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
    case 'mic_setup_status':
      return micView;
    case 'soundboard_levels_get':
      return levels;
    case 'soundboard_meter_start':
      return { voice: meterVoice };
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
const { loadDeviceSettings } = await import('../../web/app/views/settings.js');
const { loadMicSetup } = await import('../../web/app/views/mic-settings.js');
const { MIC_GAIN_RANGE, gainToSlider } = await import('../../web/app/core/sound-engine.js');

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

beforeEach(async () => {
  // A meter left running by a test is stopped by leaving the page.
  if (state.page === 'settings') {
    state.page = 'guild';
    await wait(120);
  }
  deviceSettings = { soundboard: { monitor: false, micMode: 'voice', micOffsetDb: 0, micGainDb: 0, voiceLufs: null } };
  micView = { ...INSTALLED };
  levels = { running: false, voiceDb: null, soundDb: null, voiceLufs: -24, micGainDb: -6 };
  meterVoice = 'ok';
  state.guilds = [];
  state.activeGuildId = null;
  await openPage();
  commands.length = 0;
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

test('the meter opens the microphone only on the click, then polls the levels', async () => {
  await wait(150);
  assert.equal(count('soundboard_meter_start'), 0, 'the microphone opens without a click');
  assert.equal(textOf(byId('settings-soundboard-meter-voice-db')), '—', 'a silent bar reads a dash');
  levels = { running: true, voiceDb: -30, soundDb: -12, voiceLufs: -24, micGainDb: -6 };
  await fire('settings-soundboard-meter', 'click');
  assert.equal(count('soundboard_meter_start'), 1);
  assert.equal(textOf(byId('settings-soundboard-meter')), 'Arrêter');
  await wait(200);
  assert.ok(count('soundboard_levels_get') >= 2, `${count('soundboard_levels_get')} polls`);
  assert.equal(count('soundboard_meter_start'), 1, 'a poll starts the meter again');
  assert.equal(byId('settings-soundboard-meter-voice').style.width, '50%');
  assert.equal(byId('settings-soundboard-meter-sound').style.width, '80%');
  assert.equal(textOf(byId('settings-soundboard-meter-voice-db')), '−30 dB');
  assert.equal(textOf(byId('settings-soundboard-meter-sound-db')), '−12 dB');

  await fire('settings-soundboard-meter', 'click');
  assert.equal(count('soundboard_meter_stop'), 1, '« Arrêter » does not stop the meter');
  assert.equal(textOf(byId('settings-soundboard-meter')), 'Tester mes niveaux');
  await wait(60);
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling after « Arrêter »');
});

test('the meter stops polling once the shell has stopped it', async () => {
  levels = { running: true, voiceDb: -20, soundDb: null, voiceLufs: -24, micGainDb: -6 };
  await fire('settings-soundboard-meter', 'click');
  await wait(100);
  const page = view.children[0];
  levels = { ...levels, running: false };
  await wait(100);
  assert.equal(view.children[0], page, 'the end of the meter repaints the whole page');
  assert.equal(textOf(byId('settings-soundboard-meter-voice-db')), '—', 'the bars are not emptied');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling after the two minutes');
  assert.equal(textOf(byId('settings-soundboard-meter')), 'Tester mes niveaux');
});

test('leaving the page stops the meter and its polling', async () => {
  levels = { running: true, voiceDb: -20, soundDb: null, voiceLufs: -24, micGainDb: -6 };
  await fire('settings-soundboard-meter', 'click');
  await wait(100);
  state.page = 'guild';
  await wait(120);
  assert.equal(count('soundboard_meter_stop'), 1, 'the microphone stays open after leaving');
  const polls = count('soundboard_levels_get');
  await wait(150);
  assert.equal(count('soundboard_levels_get'), polls, 'still polling after leaving');
  await openPage();
});

test('the meter button keeps the keyboard focus across start and stop', async () => {
  levels = { running: true, voiceDb: -20, soundDb: null, voiceLufs: -24, micGainDb: -6 };
  byId('settings-soundboard-meter').focus();
  await fire('settings-soundboard-meter', 'click');
  assert.equal(textOf(byId('settings-soundboard-meter')), 'Arrêter');
  assert.equal(document.activeElement, byId('settings-soundboard-meter'), 'the focus is lost on start');
  await fire('settings-soundboard-meter', 'click');
  assert.equal(textOf(byId('settings-soundboard-meter')), 'Tester mes niveaux');
  assert.equal(document.activeElement, byId('settings-soundboard-meter'), 'the focus is lost on stop');
});

test('the voice line is written only when its text changes', async () => {
  levels = { running: true, voiceDb: -20, soundDb: -20, voiceLufs: -24, micGainDb: -6 };
  await fire('settings-soundboard-meter', 'click');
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
  await fire('settings-soundboard-meter', 'click');
});

for (const [name, leave] of [
  ['the window hidden', () => {
    document.visibilityState = 'hidden';
    emitDocument('visibilitychange');
  }],
  ['the page hidden for good', () => emitWindow('pagehide', { persisted: false })],
]) {
  test(`${name} stops the meter and its polling`, async () => {
    levels = { running: true, voiceDb: -20, soundDb: null, voiceLufs: -24, micGainDb: -6 };
    await fire('settings-soundboard-meter', 'click');
    await wait(100);
    leave();
    await wait(0);
    document.visibilityState = 'visible';
    assert.equal(count('soundboard_meter_stop'), 1, 'the microphone stays open');
    const polls = count('soundboard_levels_get');
    await wait(150);
    assert.equal(count('soundboard_levels_get'), polls, 'still polling');
    assert.equal(textOf(byId('settings-soundboard-meter')), 'Tester mes niveaux');
  });
}

test('a visible window leaves the meter running', async () => {
  levels = { running: true, voiceDb: -20, soundDb: null, voiceLufs: -24, micGainDb: -6 };
  await fire('settings-soundboard-meter', 'click');
  emitDocument('visibilitychange');
  await wait(100);
  assert.equal(count('soundboard_meter_stop'), 0);
  await fire('settings-soundboard-meter', 'click');
});

test('the meter says when the voice cannot be measured', async () => {
  meterVoice = 'apo_disabled';
  levels = { running: true, voiceDb: null, soundDb: -12, voiceLufs: null, micGainDb: 0 };
  await fire('settings-soundboard-meter', 'click');
  assert.match(textOf(byId('settings-soundboard-meter-note')), /désactivé.*« Micro \(soundboard\) »/);
  await fire('settings-soundboard-meter', 'click');
});

test('« Jouer » plays a sound of the active guild', async () => {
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
  await fire('settings-soundboard-play-sound', 'change', { value: 's-bruh' });
  await fire('settings-soundboard-play', 'click');
  assert.deepEqual(
    commands.filter((call) => call.name === 'soundboard_play').map((call) => call.payload),
    [{ itemId: 's-bruh' }],
  );
});
