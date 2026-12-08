// « Soundboard » section of the device settings page: where the soundboard's
// sounds are heard (output of the headphones, on or off), their volumes in the
// microphone and in the headphones, what a new sound does to the one playing,
// muting the user's voice meanwhile, and push-to-talk (key, release delay,
// limits).
//
// What the section shows comes from core/sound-engine.js (pure, tested); this
// module holds the output list and the key capture, and saves through
// `settings_set` like the rest of the page.

import { h } from '../core/dom.js';
import { invoke } from '../core/ipc.js';
import {
  ENGINE_SECTION_TITLE,
  MODE_OPTIONS,
  MUTE_VOICE_HINT,
  OUTPUT_HINT,
  PTT_HINT,
  PTT_LIMITS_HINT,
  RELEASE_MAX_MS,
  VOLUME_MAX,
  capturedKey,
  enginePatch,
  engineSettings,
  keyLabel,
  outputOptions,
} from '../core/sound-engine.js';
import { state } from '../core/state.js';
import { applyPatch, controlRow, debounce, hint, rangeControl, section, switchRow } from './settings.js';
import { renderView } from './view.js';

let outputs = null;
let outputsLoading = false;
let capturing = false;
// The layout's characters by key place (`null`: unknown, US names instead).
let layout = null;
let layoutAsked = false;

function repaint() {
  if (state.page === 'settings') {
    renderView();
  }
}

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
const REVEALS_ROWS = new Set(['monitor', 'pushToTalk']);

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

function volumeRow(label, id, field, value) {
  return controlRow(
    label,
    rangeControl({
      id,
      min: 0,
      max: VOLUME_MAX,
      value,
      format: (percent) => `${percent} %`,
      defaultValue: 100,
      onInput: (percent) => debounce(field, () => save(field, percent)),
    }),
    id,
  );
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
      volumeRow('Volume dans le casque', 'settings-soundboard-monitor-volume', 'monitorVolume', engine.monitorVolume),
    );
  }
  rows.push(
    volumeRow('Volume dans le micro', 'settings-soundboard-mic-volume', 'micVolume', engine.micVolume),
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
