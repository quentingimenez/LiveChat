// « Soundboard » section of the device settings page: where the soundboard's
// sounds are heard (output of the headphones, on or off), their volumes in dB
// in the headphones and in the microphone (following the user's voice, or
// fixed), a live level meter of the voice and the sounds, what a new sound
// does to the one playing, muting the user's voice meanwhile, and push-to-talk
// (key, release delay, limits).
//
// What the section shows comes from core/sound-engine.js and
// core/level-meter.js (pure, tested); this module holds the output list, the
// key capture and the meter, and saves through `settings_set` like the rest of
// the page.
//
// The meter opens the microphone (`soundboard_meter_start`): only on the
// user's click, never on a poll. While it runs, `soundboard_levels_get` is
// polled every 50 ms; the polling ends with « Arrêter », when the shell says
// the meter stopped (after two minutes) and when the page is left, which also
// stops the meter.

import { h } from '../core/dom.js';
import { invoke } from '../core/ipc.js';
import { idleMeter, meterPercent, step } from '../core/level-meter.js';
import {
  ENGINE_SECTION_TITLE,
  MIC_GAIN_RANGE,
  MONITOR_GAIN_RANGE,
  MODE_OPTIONS,
  MUTE_VOICE_HINT,
  OUTPUT_HINT,
  PTT_HINT,
  OFFSET_RANGE,
  PTT_LIMITS_HINT,
  RELEASE_MAX_MS,
  capturedKey,
  dbLabel,
  enginePatch,
  engineSettings,
  gainToSlider,
  keyLabel,
  meterVoiceNote,
  outputOptions,
  sliderToGain,
  voiceStatus,
} from '../core/sound-engine.js';
import { state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { micApoState } from './mic-settings.js';
import { applyPatch, controlRow, debounce, hint, rangeControl, section, switchRow } from './settings.js';
import { playSoundboardSound, soundboardSounds, subscribeSoundboard } from './soundboard.js';
import { renderView } from './view.js';

let outputs = null;
let outputsLoading = false;
let capturing = false;
// The layout's characters by key place (`null`: unknown, US names instead).
let layout = null;
let layoutAsked = false;

const METER_POLL_MS = 50;
// The voice line is read again at most this often while the meter is off.
const LEVELS_REFRESH_MS = 5000;
const VOICE_STATUS_ID = 'settings-soundboard-voice-status';

// The last `soundboard_levels_get` answer, and when it was asked for.
let levels = null;
let levelsAskedAt = null;
// The engine settings last painted: the voice line is written in place.
let shownEngine = null;
const meter = {
  running: false,
  starting: false,
  // `soundboard_meter_start`'s `voice`: whether the voice is measured.
  voice: null,
  timer: null,
  polling: false,
  lastAt: 0,
  bars: { voice: idleMeter(), sound: idleMeter() },
};
// The sound picked in the « Jouer » list.
let playPick = null;

function repaint() {
  if (state.page === 'settings') {
    renderView();
  }
}

const PLAY_BOX_ID = 'settings-soundboard-play-box';

// The active guild's sounds land after the page is painted: the « Jouer »
// list is rebuilt in place (a soundboard change never repaints the page).
subscribeSoundboard((kind) => {
  const box = kind === 'data' && state.page === 'settings' ? document.getElementById(PLAY_BOX_ID) : null;
  if (box) {
    box.replaceChildren(...playControls());
  }
});

// Reads the outputs again (on opening the page, and on « Actualiser »).
export async function loadOutputs() {
  if (outputsLoading) {
    return;
  }
  outputsLoading = true;
  try {
    const view = await invoke('soundboard_outputs_get');
    outputs = view && Array.isArray(view.outputs) ? view.outputs : [];
  } catch (error) {
    outputs = [];
    console.warn('Sorties audio illisibles :', error);
  } finally {
    outputsLoading = false;
  }
  repaint();
}

// Asks once for the keyboard layout, so a key reads as printed on it.
function loadLayout() {
  layoutAsked = true;
  const keyboard = navigator.keyboard;
  if (!keyboard || typeof keyboard.getLayoutMap !== 'function') {
    return;
  }
  keyboard.getLayoutMap().then(
    (map) => {
      layout = map;
      repaint();
    },
    (error) => console.warn('Disposition du clavier illisible :', error),
  );
}

// Switches that show or hide rows of the section.
const REVEALS_ROWS = new Set(['monitor', 'micMode', 'pushToTalk']);

function save(field, value) {
  return applyPatch(enginePatch(field, value), { revealsRows: REVEALS_ROWS.has(field) });
}

function toggle(id, checked, field) {
  return h('input', {
    id,
    type: 'checkbox',
    checked,
    onChange: (event) => save(field, event.target.checked),
  });
}

function outputSelect(engine) {
  const select = h(
    'select',
    {
      id: 'settings-soundboard-output',
      class: 'field is-long',
      onChange: (event) => save('outputId', event.target.value || null),
    },
    outputOptions(outputs, engine.outputId).map((option) => h('option', { value: option.value }, option.label)),
  );
  select.value = engine.outputId || '';
  return select;
}

// A gain slider: mute at its first position, then one position per dB.
function gainRow(label, id, field, value, range, extra = []) {
  return controlRow(
    label,
    [
      ...rangeControl({
        id,
        min: 0,
        max: gainToSlider(range.max, range),
        value: gainToSlider(value, range),
        format: (position) => dbLabel(sliderToGain(position, range)),
        defaultValue: gainToSlider(0, range),
        onInput: (position) => debounce(field, () => save(field, sliderToGain(position, range))),
      }),
      ...extra,
    ],
    id,
  );
}

function offsetRow(engine, extra) {
  const id = 'settings-soundboard-mic-offset';
  return controlRow(
    'Sons par rapport à ma voix',
    [
      ...rangeControl({
        id,
        min: OFFSET_RANGE.min,
        max: OFFSET_RANGE.max,
        value: engine.micOffsetDb,
        format: dbLabel,
        defaultValue: 0,
        onInput: (db) => debounce('micOffsetDb', () => save('micOffsetDb', db)),
      }),
      ...extra,
    ],
    id,
  );
}

function modeRadio(engine, value, label, disabled) {
  const id = `settings-soundboard-mic-mode-${value}`;
  return h(
    'label',
    { class: 'settings-radio', for: id },
    h('input', {
      id,
      type: 'radio',
      name: 'settings-soundboard-mic-mode',
      value,
      checked: engine.micMode === value,
      disabled,
      onChange: (event) => {
        if (event.target.checked) {
          save('micMode', value);
        }
      },
    }),
    label,
  );
}

// --- voice line and level meter ---

function voiceLine(engine) {
  const apo = micApoState();
  const lufs = levels && Number.isFinite(levels.voiceLufs) ? levels.voiceLufs : engine.voiceLufs;
  return voiceStatus({
    micMode: engine.micMode,
    voiceLufs: lufs,
    micGainDb: levels ? levels.micGainDb : undefined,
    apoInstalled: apo ? apo.installed : null,
    apoDisabled: apo ? apo.disabled : false,
  });
}

// A hint whose text changes in place (the voice line, the meter's note).
function liveHint(id, text) {
  return h(
    'div',
    { class: 'settings-hint-wrap' },
    h('p', { class: 'settings-hint', id, role: 'status', hidden: text === '' }, text),
  );
}

function writeVoiceStatus() {
  const line = shownEngine && document.getElementById(VOICE_STATUS_ID);
  if (!line) {
    return;
  }
  const text = voiceLine(shownEngine);
  line.replaceChildren(document.createTextNode(text));
  line.hidden = text === '';
}

// Reads the voice's loudness and the gain applied, meter running or not.
async function loadLevels() {
  levelsAskedAt = Date.now();
  try {
    levels = await invoke('soundboard_levels_get');
  } catch (error) {
    console.warn('Niveaux de la soundboard illisibles :', error);
    return;
  }
  writeVoiceStatus();
}

function paintBars() {
  for (const kind of ['voice', 'sound']) {
    const bar = meter.bars[kind];
    const fill = document.getElementById(`settings-soundboard-meter-${kind}`);
    const peak = document.getElementById(`settings-soundboard-meter-${kind}-peak`);
    if (fill) {
      fill.style.width = `${Math.round(meterPercent(bar.level) * 10) / 10}%`;
    }
    if (peak) {
      peak.style.left = `${Math.round(meterPercent(bar.peak) * 10) / 10}%`;
    }
  }
}

function endPolling() {
  clearInterval(meter.timer);
  meter.timer = null;
  meter.running = false;
  meter.voice = null;
  meter.bars = { voice: idleMeter(), sound: idleMeter() };
}

async function stopMeter() {
  if (!meter.running) {
    return;
  }
  endPolling();
  repaint();
  try {
    await invoke('soundboard_meter_stop');
  } catch (error) {
    console.warn('Arrêt du test des niveaux impossible :', error);
  }
}

async function pollLevels() {
  if (state.page !== 'settings') {
    // The page was left: the microphone is closed again.
    stopMeter();
    return;
  }
  if (meter.polling) {
    return;
  }
  meter.polling = true;
  let next = null;
  try {
    next = await invoke('soundboard_levels_get');
  } catch (error) {
    console.warn('Niveaux de la soundboard illisibles :', error);
  } finally {
    meter.polling = false;
  }
  if (!meter.running || !next) {
    return;
  }
  levels = next;
  levelsAskedAt = Date.now();
  if (!next.running) {
    // The shell stopped it (two minutes): nothing to stop here.
    endPolling();
    repaint();
    return;
  }
  const now = performance.now();
  const elapsed = now - meter.lastAt;
  meter.lastAt = now;
  meter.bars = {
    voice: step(meter.bars.voice, next.voiceDb, elapsed),
    sound: step(meter.bars.sound, next.soundDb, elapsed),
  };
  paintBars();
  writeVoiceStatus();
}

// The user's click: opens the microphone for the meter, then polls.
async function startMeter() {
  if (meter.running || meter.starting) {
    return;
  }
  meter.starting = true;
  repaint();
  let answer = null;
  try {
    answer = await invoke('soundboard_meter_start');
  } catch (error) {
    notify('Le test des niveaux n’a pas pu démarrer.', true);
    console.warn('Test des niveaux impossible :', error);
  } finally {
    meter.starting = false;
  }
  if (answer && state.page === 'settings') {
    meter.running = true;
    meter.voice = answer.voice;
    meter.bars = { voice: idleMeter(), sound: idleMeter() };
    meter.lastAt = performance.now();
    meter.timer = setInterval(pollLevels, METER_POLL_MS);
  } else if (answer) {
    invoke('soundboard_meter_stop').catch(() => {});
  }
  repaint();
}

function meterBar(kind, label) {
  const bar = meter.bars[kind];
  const fill = h('span', { class: 'settings-meter-fill', id: `settings-soundboard-meter-${kind}` });
  const peak = h('span', { class: 'settings-meter-peak', id: `settings-soundboard-meter-${kind}-peak` });
  fill.style.width = `${Math.round(meterPercent(bar.level) * 10) / 10}%`;
  peak.style.left = `${Math.round(meterPercent(bar.peak) * 10) / 10}%`;
  return h(
    'span',
    { class: 'settings-meter' },
    h('span', { class: 'settings-meter-label' }, label),
    h('span', { class: 'settings-meter-track', 'aria-hidden': 'true' }, fill, peak),
  );
}

// The « Jouer » list and button, nothing without a sound.
function playControls() {
  const sounds = soundboardSounds();
  if (sounds.length === 0) {
    return [];
  }
  if (!sounds.some((sound) => sound.id === playPick)) {
    playPick = sounds[0].id;
  }
  const select = h(
    'select',
    {
      id: 'settings-soundboard-play-sound',
      class: 'field',
      'aria-label': 'Son à jouer',
      onChange: (event) => {
        playPick = event.target.value;
      },
    },
    sounds.map((sound) => h('option', { value: sound.id }, sound.label)),
  );
  select.value = playPick;
  return [
    select,
    h(
      'button',
      { class: 'btn', type: 'button', id: 'settings-soundboard-play', onClick: () => playPick && playSoundboardSound(playPick) },
      '\u25b6 Jouer',
    ),
  ];
}

function meterRow() {
  const label = meter.starting ? 'Ouverture du micro…' : meter.running ? 'Arrêter' : 'Tester mes niveaux';
  return controlRow('Niveaux', [
    h(
      'button',
      {
        class: 'btn',
        type: 'button',
        id: 'settings-soundboard-meter',
        disabled: meter.starting,
        onClick: () => (meter.running ? stopMeter() : startMeter()),
      },
      label,
    ),
    meterBar('voice', 'Ma voix'),
    meterBar('sound', 'Soundboard'),
    h('span', { class: 'settings-meter-play', id: PLAY_BOX_ID }, ...playControls()),
    liveHint('settings-soundboard-meter-note', meter.running ? meterVoiceNote(meter.voice) : ''),
  ]);
}

function micRows(engine) {
  const apo = micApoState();
  const voiceOff = Boolean(apo && (!apo.installed || apo.disabled));
  const status = liveHint(VOICE_STATUS_ID, voiceLine(engine));
  return [
    controlRow('Volume des sons dans le micro', [
      h(
        'span',
        { class: 'settings-radios', role: 'radiogroup', 'aria-label': 'Volume des sons dans le micro' },
        modeRadio(engine, 'voice', 'Suivre ma voix', voiceOff),
        modeRadio(engine, 'fixed', 'Fixe', false),
      ),
    ]),
    engine.micMode === 'voice'
      ? offsetRow(engine, [status])
      : gainRow('Gain des sons dans le micro', 'settings-soundboard-mic-gain', 'micGainDb', engine.micGainDb, MIC_GAIN_RANGE, [status]),
    meterRow(),
  ];
}

function modeSelect(engine) {
  const select = h(
    'select',
    {
      id: 'settings-soundboard-mode',
      class: 'field',
      onChange: (event) => save('mode', event.target.value),
    },
    MODE_OPTIONS.map((option) => h('option', { value: option.value }, option.label)),
  );
  select.value = engine.mode;
  return select;
}

// Waits for one key: its place is saved, Escape cancels.
function captureKey() {
  if (capturing) {
    return;
  }
  capturing = true;
  repaint();
  const onKey = (event) => {
    const code = capturedKey(event);
    if (code === undefined) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    window.removeEventListener('keydown', onKey, true);
    capturing = false;
    if (code === null) {
      repaint();
      return;
    }
    save('pushToTalkKey', code);
  };
  window.addEventListener('keydown', onKey, true);
}

function keyControls(engine) {
  return [
    h('span', { class: 'settings-value', 'data-ptt-key': engine.pushToTalkKey || '' }, keyLabel(engine.pushToTalkKey, layout)),
    h(
      'button',
      { class: 'btn', type: 'button', id: 'settings-soundboard-ptt-key', onClick: captureKey },
      capturing ? 'Appuie sur une touche… (Échap : annuler)' : 'Choisir la touche',
    ),
    engine.pushToTalkKey
      ? h('button', { class: 'btn is-quiet', type: 'button', onClick: () => save('pushToTalkKey', null) }, 'Retirer')
      : null,
  ];
}

function releaseField(engine) {
  return h('input', {
    id: 'settings-soundboard-ptt-release',
    class: 'field settings-number',
    type: 'number',
    min: '0',
    max: String(RELEASE_MAX_MS),
    step: '50',
    value: String(engine.pushToTalkReleaseMs),
    onChange: (event) => {
      const next = Number(event.target.value);
      if (!Number.isInteger(next) || next < 0 || next > RELEASE_MAX_MS) {
        event.target.value = String(engine.pushToTalkReleaseMs);
        return;
      }
      save('pushToTalkReleaseMs', next);
    },
  });
}

export function renderSoundEngine(settings) {
  if (outputs === null && !outputsLoading) {
    queueMicrotask(loadOutputs);
  }
  if (!layoutAsked) {
    loadLayout();
  }
  const engine = engineSettings(settings && settings.soundboard);
  shownEngine = engine;
  if (!meter.running && (levelsAskedAt === null || Date.now() - levelsAskedAt > LEVELS_REFRESH_MS)) {
    levelsAskedAt = Date.now();
    queueMicrotask(loadLevels);
  }
  const rows = [
    switchRow(
      'Écouter dans le casque',
      toggle('settings-soundboard-monitor', engine.monitor, 'monitor'),
      'settings-soundboard-monitor',
    ),
  ];
  if (engine.monitor) {
    rows.push(
      controlRow(
        'Sortie',
        [
          outputSelect(engine),
          h('button', { class: 'btn is-quiet', type: 'button', onClick: loadOutputs }, 'Actualiser'),
          hint(OUTPUT_HINT),
        ],
        'settings-soundboard-output',
      ),
      gainRow('Volume dans le casque', 'settings-soundboard-monitor-volume', 'monitorGainDb', engine.monitorGainDb, MONITOR_GAIN_RANGE),
    );
  }
  rows.push(
    ...micRows(engine),
    controlRow('Plusieurs sons', modeSelect(engine), 'settings-soundboard-mode'),
    switchRow(
      'Couper ma voix',
      toggle('settings-soundboard-mute-voice', engine.muteVoice, 'muteVoice'),
      'settings-soundboard-mute-voice',
      MUTE_VOICE_HINT,
    ),
    switchRow(
      'Push-to-talk',
      toggle('settings-soundboard-ptt', engine.pushToTalk, 'pushToTalk'),
      'settings-soundboard-ptt',
      PTT_HINT,
    ),
  );
  if (engine.pushToTalk) {
    rows.push(
      controlRow('Touche', keyControls(engine)),
      controlRow('Relâcher après (ms)', releaseField(engine), 'settings-soundboard-ptt-release'),
    );
  }
  rows.push(hint(PTT_LIMITS_HINT));
  return section(ENGINE_SECTION_TITLE, rows);
}
