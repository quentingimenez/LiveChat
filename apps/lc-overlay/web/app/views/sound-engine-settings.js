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
// The meter has no button: it runs while the settings page shows it and the
// window is visible. One `soundboard_meter_start` (it opens the microphone
// if no application has it) when the page is entered or the window shows
// again, never from a poll or a repaint; then `soundboard_levels_get` is
// polled every 50 ms, which renews the shell's 2 s lease. Leaving the page,
// hiding the window or putting the page away stops it (`soundboard_meter_stop`)
// at once. The shell ends it while the board is hidden or minimised (and
// refuses to start it then), which WebView2 may not report: a meter the
// shell ended, or a start it refused, waits for the window's focus, its
// showing again or a new entry, never a poll or a repaint.

import { h } from '../core/dom.js';
import { invoke } from '../core/ipc.js';
import { idleMeter, meterPercent, meterReadout, step } from '../core/level-meter.js';
import {
  ENGINE_SECTION_TITLE,
  METER_START_FAILED,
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
  PREVIEW_NOTE,
  sliderToGain,
  voiceStatus,
} from '../core/sound-engine.js';
import { state } from '../core/state.js';
import { micApoState, micStateReading } from './mic-settings.js';
import { applyPatch, controlRow, debounce, hint, rangeControl, section, switchRow } from './settings.js';
import { previewSoundboardSound, soundboardSounds, subscribeSoundboard } from './soundboard.js';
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
const METER_NOTE_ID = 'settings-soundboard-meter-note';

// The last `soundboard_levels_get` answer, and when it was asked for.
let levels = null;
let levelsAskedAt = null;
// The engine settings last painted: the voice line is written in place.
let shownEngine = null;
const meter = {
  // The page is shown and visible: the meter is wanted. Set once per entry,
  // so a repaint or a poll never starts it again.
  shown: false,
  // The last `soundboard_meter_start` of this entry failed.
  failed: false,
  // Wanted but not running: the shell ended it or refused to start it. It
  // starts again on the window's focus, its showing again or an entry.
  idle: false,
  running: false,
  starting: false,
  // `soundboard_meter_start`'s `voice`: whether the voice is measured.
  voice: null,
  // The LiveChat microphone when the meter started (`apoKey`).
  apo: null,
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

// A hidden window stops the meter, shown again on the settings page it
// starts again; a page put away stops it: the microphone is not left open
// behind the user's back.
document.addEventListener('visibilitychange', () => followMeterPage('visibility'));
// A restored window may say nothing but its focus (WebView2, minimised).
window.addEventListener('focus', () => followMeterPage('focus'));
window.addEventListener('pagehide', () => {
  meter.shown = false;
  stopMeter();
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
    listening: meterListens(),
  });
}

// A hint whose text changes in place (the voice line, the meter's note).
// `data-text` keeps what it says, so it is written again only on a change.
function liveHint(id, text) {
  return h(
    'div',
    { class: 'settings-hint-wrap' },
    h('p', { class: 'settings-hint', id, role: 'status', hidden: text === '', 'data-text': text }, text),
  );
}

// Writes a text in place, only when it changes: a live region is read out
// on every write, and the meter polls 20 times a second.
function writeText(node, text) {
  if (!node || node.getAttribute('data-text') === text) {
    return;
  }
  node.setAttribute('data-text', text);
  node.replaceChildren(document.createTextNode(text));
}

function writeLiveHint(id, text) {
  const node = document.getElementById(id);
  writeText(node, text);
  if (node) {
    node.hidden = text === '';
  }
}

function writeVoiceStatus() {
  if (shownEngine) {
    writeLiveHint(VOICE_STATUS_ID, voiceLine(shownEngine));
  }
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
    writeText(document.getElementById(`settings-soundboard-meter-${kind}-db`), meterReadout(bar.level));
  }
}

// What the note under the meter says: why the voice is not measured, or
// that the meter could not start.
function meterNote() {
  if (meter.running) {
    return meterVoiceNote(meter.voice);
  }
  return meter.failed ? METER_START_FAILED : '';
}

// Whether the page hears the microphone now, or is about to.
function meterListens() {
  return !(meter.failed || meter.idle || (meter.running && meter.voice !== 'ok'));
}

// The meter's bars, note and the voice line follow its state in place: no
// repaint.
function syncMeter() {
  paintBars();
  writeLiveHint(METER_NOTE_ID, meterNote());
  writeVoiceStatus();
}

function endPolling() {
  clearInterval(meter.timer);
  meter.timer = null;
  meter.running = false;
  meter.voice = null;
  meter.bars = { voice: idleMeter(), sound: idleMeter() };
}

// The LiveChat microphone as far as the meter cares: installed, on, on
// which microphone, and how many changes of it were done (each restarted
// the audio service, ending the stream the meter held); `null` while its
// state is unknown or read again.
function apoKey() {
  if (micStateReading()) {
    return null;
  }
  const apo = micApoState();
  return apo ? JSON.stringify([apo.installed, apo.disabled, apo.endpoint, apo.changesDone]) : null;
}

// The LiveChat microphone was installed, turned on or off, moved, or changed
// in any way since the meter started: started again, the shell opens or
// closes the microphone and says whether the voice is measured. A state
// learned only after the start is no change.
function followApo() {
  if (!meter.running) {
    return;
  }
  const apo = apoKey();
  if (meter.apo === null) {
    meter.apo = apo;
  } else if (apo !== null && apo !== meter.apo) {
    stopMeter();
    startMeter();
  }
}

// The last `soundboard_meter_stop` sent, settled once the shell has run it.
// The shell runs a stop and a start side by side, so a start waits for it:
// a stop landing after the start would close the meter it opened.
let lastStop = Promise.resolve();

function sendStop() {
  lastStop = invoke('soundboard_meter_stop').catch((error) => {
    console.warn('Arrêt du vu-mètre impossible :', error);
  });
  return lastStop;
}

// Ends the polling and closes the microphone. A start still waiting for its
// answer closes it when the answer lands (see `startMeter`).
async function stopMeter() {
  meter.failed = false;
  if (!meter.running) {
    return;
  }
  endPolling();
  syncMeter();
  await sendStop();
}

// Starts or stops the meter as its panel and the window are shown or not.
// `trigger`: `paint` after each paint of the view (the page changed, or
// not), `entry` when the settings are opened, `visibility` and `focus` from
// the window. It starts once per entry, the panel painted; a meter the
// shell ended or refused starts again on anything but a paint.
export function followMeterPage(trigger = 'paint') {
  const shown =
    state.page === 'settings' &&
    document.visibilityState === 'visible' &&
    document.querySelector('#view .settings-meter-panel') !== null;
  if (!shown) {
    if (meter.shown) {
      meter.shown = false;
      meter.idle = false;
      stopMeter();
    }
    return;
  }
  if (!meter.shown || (meter.idle && trigger !== 'paint')) {
    meter.shown = true;
    meter.idle = false;
    startMeter();
  } else {
    followApo();
  }
}

async function pollLevels() {
  if (state.page !== 'settings') {
    // The page was left without a paint of the view.
    followMeterPage();
    return;
  }
  // The microphone may have changed during a start, with no paint after.
  followApo();
  if (meter.polling || !meter.running) {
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
    // The shell ended it (board hidden or minimised, or its lease ran out):
    // never started again from here nor by a repaint, only by the window's
    // focus, its showing again or an entry.
    endPolling();
    meter.idle = true;
    syncMeter();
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

// Opens the microphone for the meter, then polls. A voice that cannot be
// measured (`apo_missing`, `apo_disabled`, `mic_failed`) still polls: the
// sound bar works, the note says why.
async function startMeter() {
  if (meter.running || meter.starting) {
    return;
  }
  meter.starting = true;
  meter.failed = false;
  meter.apo = apoKey();
  let answer = null;
  try {
    await lastStop;
    answer = await invoke('soundboard_meter_start');
  } catch (error) {
    console.warn('Vu-mètre impossible :', error);
  } finally {
    meter.starting = false;
  }
  if (!answer) {
    // Said under the meter; tried again on the window's focus, its showing
    // again or an entry, never from here nor by a repaint.
    meter.failed = meter.shown;
    meter.idle = meter.shown;
    syncMeter();
    return;
  }
  if (answer.voice === 'off_screen') {
    // The board is hidden or minimised: the shell opened nothing. Not a
    // failure, no note; started again like an ended meter.
    meter.idle = meter.shown;
    syncMeter();
    return;
  }
  if (!meter.shown) {
    // The page was left or hidden while the microphone opened. Left and
    // entered again meanwhile, this start serves the new entry.
    sendStop();
    return;
  }
  meter.running = true;
  meter.voice = answer.voice;
  meter.bars = { voice: idleMeter(), sound: idleMeter() };
  meter.lastAt = performance.now();
  meter.timer = setInterval(pollLevels, METER_POLL_MS);
  syncMeter();
  // The first levels at once: the voice line does not wait for the timer.
  pollLevels();
}

function meterBar(kind, label) {
  const bar = meter.bars[kind];
  const fill = h('span', { class: 'settings-meter-fill', id: `settings-soundboard-meter-${kind}` });
  const peak = h('span', { class: 'settings-meter-peak', id: `settings-soundboard-meter-${kind}-peak` });
  fill.style.width = `${Math.round(meterPercent(bar.level) * 10) / 10}%`;
  peak.style.left = `${Math.round(meterPercent(bar.peak) * 10) / 10}%`;
  const readout = meterReadout(bar.level);
  return h(
    'div',
    { class: 'settings-meter' },
    h('span', { class: 'settings-meter-label' }, label),
    h('span', { class: 'settings-meter-track', 'aria-hidden': 'true' }, fill, peak),
    h('span', { class: 'settings-meter-db', id: `settings-soundboard-meter-${kind}-db`, 'data-text': readout }, readout),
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
      { class: 'btn', type: 'button', id: 'settings-soundboard-play', onClick: () => playPick && previewSoundboardSound(playPick) },
      '\u25b6 Jouer',
    ),
    h('p', { class: 'settings-hint settings-meter-play-note' }, PREVIEW_NOTE),
  ];
}

// A row per bar (label, bar, dB), the « Jouer » row, then the note.
function meterRow() {
  return controlRow(
    'Niveaux',
    h(
      'div',
      { class: 'settings-meter-panel' },
      meterBar('voice', 'Ma voix'),
      meterBar('sound', 'Soundboard'),
      h('div', { class: 'settings-meter-play', id: PLAY_BOX_ID }, ...playControls()),
      liveHint(METER_NOTE_ID, meterNote()),
    ),
  );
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
