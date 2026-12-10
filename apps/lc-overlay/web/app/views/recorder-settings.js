// « Enregistreur de replay » section of the device settings page: turns the
// recorder on, picks how many seconds it keeps, shows what it hears and
// saves a replay, which then opens in the montage editor.
//
// Texts and choices come from core/recorder.js (pure, tested); this module
// holds the state and talks to the shell.

import { h } from '../core/dom.js';
import { invoke } from '../core/ipc.js';
import {
  createRecorderCommands,
  durationHint,
  formatSeconds,
  RECORDER_HINT,
  RECORDER_MIC_HINT,
  RECORDER_SAVE_HINT,
  RECORDER_SECTION_TITLE,
  recorderEnabledPatch,
  recorderSecondsOptions,
  recorderSecondsPatch,
  recorderStatusText,
  replayErrorMessage,
} from '../core/recorder.js';
import { state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { applyPatch, controlRow, hint, section, switchRow } from './settings.js';
import { renderView } from './view.js';

const STATUS_ID = 'settings-recorder-status';
// The status line follows the lanes heard while the page is shown.
const STATUS_REFRESH_MS = 2000;

const commands = createRecorderCommands(invoke);

let status = null;
let loading = false;
let saving = false;
let refreshTimer = null;

// Writes the status line in place: a full render would close an open select.
function showStatus() {
  const line = document.getElementById(STATUS_ID);
  if (line) {
    line.textContent = recorderStatusText(status);
  }
}

export async function loadRecorderStatus() {
  if (loading) {
    return;
  }
  loading = true;
  try {
    status = await commands.status();
  } catch (error) {
    status = { available: false, running: false, lanes: [] };
    console.warn('État de l’enregistreur illisible :', error);
  } finally {
    loading = false;
  }
  showStatus();
}

function scheduleRefresh() {
  if (refreshTimer !== null) {
    return;
  }
  refreshTimer = setTimeout(async () => {
    refreshTimer = null;
    if (state.page !== 'settings') {
      return;
    }
    await loadRecorderStatus();
    scheduleRefresh();
  }, STATUS_REFRESH_MS);
}

async function saveReplay() {
  if (saving) {
    return;
  }
  saving = true;
  renderView();
  try {
    await commands.save();
    notify('Replay sauvé : il s’ouvre dans l’éditeur de montage.');
  } catch (error) {
    notify(replayErrorMessage(String((error && error.message) || error)), true);
  } finally {
    saving = false;
    if (state.page === 'settings') {
      renderView();
    }
  }
}

export function renderRecorder(settings) {
  const recorder = (settings && settings.recorder) || { enabled: false, seconds: 30 };
  if (!status && !loading) {
    queueMicrotask(loadRecorderStatus);
  }
  scheduleRefresh();
  const enabled = h('input', {
    id: 'settings-recorder-enabled',
    type: 'checkbox',
    checked: Boolean(recorder.enabled),
    onChange: async (event) => {
      await applyPatch(recorderEnabledPatch(event.target.checked));
      loadRecorderStatus();
    },
  });
  // The select keeps the focus after a choice, so the page is not
  // repainted: its hint is rewritten here.
  const durationText = hint(durationHint(recorder.seconds));
  const seconds = h(
    'select',
    {
      id: 'settings-recorder-seconds',
      class: 'field',
      onChange: (event) => {
        durationText.querySelector('.settings-hint').textContent = durationHint(Number(event.target.value));
        return applyPatch(recorderSecondsPatch(event.target.value));
      },
    },
    recorderSecondsOptions(recorder.seconds).map((value) => h('option', { value: String(value) }, formatSeconds(value))),
  );
  seconds.value = String(recorder.seconds);
  const save = h(
    'button',
    { class: 'btn is-primary', type: 'button', disabled: !recorder.enabled || saving, onClick: saveReplay },
    saving ? 'Préparation…' : 'Sauver le replay',
  );
  return section(RECORDER_SECTION_TITLE, [
    switchRow('Garder les dernières secondes', enabled, 'settings-recorder-enabled', RECORDER_HINT),
    controlRow('Durée', [seconds, durationText], 'settings-recorder-seconds'),
    controlRow('État', [h('span', { id: STATUS_ID, role: 'status' }, recorderStatusText(status)), hint(RECORDER_MIC_HINT)]),
    controlRow('Replay', [save, hint(RECORDER_SAVE_HINT)]),
  ]);
}
