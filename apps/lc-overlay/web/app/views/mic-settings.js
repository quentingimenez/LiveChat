// « Micro (soundboard) » section of the device settings page: one box per
// microphone the soundboard plays into, « Appliquer » to set the LiveChat
// microphone component on exactly the ticked ones (one UAC prompt and one
// audio restart for all the changes, done by the shell's elevated helper),
// repair, disable or remove it, and a test chime into the microphones.
//
// What the section shows comes from core/mic-setup.js (pure, tested); the
// state the shell reports is shared with the Soundboard tab
// (core/mic-state.js); this module holds the ticks and talks to the shell.

import { h } from '../core/dom.js';
import { invoke, listen } from '../core/ipc.js';
import { MIC_RESTART_WARNING, MIC_SECTION_TITLE, MIC_TEST_HINT, micSetupModel, runMessage, testMessage } from '../core/mic-setup.js';
import { loadMicView, micView, micViewLoading, onMicView, setMicView } from '../core/mic-state.js';
import { state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { controlRow, hint, section } from './settings.js';
import { renderView } from './view.js';

let micRunning = null;
let micTesting = false;
// Changes of the component done: each restarted the audio service, which
// ends every capture stream open before it (the level meter's too).
let micChangesDone = 0;
// The IDs ticked in the list, or null while it follows the shell's view.
let micPicks = null;

function repaint() {
  if (state.page === 'settings') {
    renderView();
  }
}

onMicView(repaint);

function settingsShows() {
  return state.page === 'settings';
}

// Windows may change the microphones while the page shows (one unplugged
// or disabled, another made the default): the section, and the microphone
// the level meter follows (`micApoState`), read their state again when the
// shell says so (`overlay://mic-devices-changed`) and when the window comes
// back to the front, one read at a time, as the Soundboard tab's banner.
function rereadIfSettings() {
  if (settingsShows()) {
    loadMicView(settingsShows);
  }
}

window.addEventListener('focus', rereadIfSettings);
listen('overlay://mic-devices-changed', rereadIfSettings);

// Ticks left unapplied do not outlive the visit: the page opens on the
// microphones the component is on.
export function forgetMicPick() {
  micPicks = null;
}

// Reads the shell's view again (on opening the page, and after a change).
export function loadMicSetup() {
  return loadMicView();
}

async function runMicAction(item) {
  if (item.action === 'refresh') {
    loadMicSetup();
    return;
  }
  if (micRunning) {
    return;
  }
  micRunning = item.action;
  repaint();
  try {
    const payload = item.endpoints ? { action: item.action, endpoints: item.endpoints } : { action: item.action };
    const response = await invoke('mic_setup_run', { payload });
    if (response && response.ok) {
      micPicks = null;
      micChangesDone += 1;
    }
    if (response && response.view) {
      setMicView(response.view);
    }
    const message = runMessage(item.action, response);
    notify(message.text, message.error);
  } catch (error) {
    notify(runMessage(item.action, null).text, true);
    console.warn('Opération sur le micro impossible :', error);
  } finally {
    micRunning = null;
    repaint();
  }
}

async function playTestSound() {
  if (micTesting) {
    return;
  }
  micTesting = true;
  repaint();
  try {
    const message = testMessage(await invoke('mic_test_sound'));
    notify(message.text, message.error);
  } catch (error) {
    notify(testMessage(null).text, true);
    console.warn('Son de test impossible :', error);
  } finally {
    micTesting = false;
    repaint();
  }
}

function actionButton(item) {
  const classes = ['btn'];
  if (item.primary) {
    classes.push('is-primary');
  }
  if (item.danger) {
    classes.push('is-quiet', 'is-danger');
  }
  const running = micRunning === item.action;
  return h(
    'button',
    {
      class: classes.join(' '),
      type: 'button',
      disabled: Boolean(micRunning),
      'data-mic-action': item.action,
      onClick: () => runMicAction(item),
    },
    running ? 'En cours…' : item.label,
  );
}

function applyButton(apply) {
  const running = micRunning === apply.run.action;
  return h(
    'button',
    {
      class: apply.primary ? 'btn is-primary' : 'btn',
      type: 'button',
      disabled: !apply.enabled || Boolean(micRunning),
      'data-mic-apply': '',
      onClick: () => runMicAction(apply.run),
    },
    running ? 'En cours…' : apply.label,
  );
}

function tick(model, id, checked) {
  const ticked = model.devices.filter((device) => device.checked).map((device) => device.id);
  micPicks = checked ? [...ticked.filter((known) => known !== id), id] : ticked.filter((known) => known !== id);
  repaint();
}

function deviceList(model) {
  return h(
    'div',
    { class: 'settings-mic-list', role: 'group', 'aria-label': 'Micros équipés' },
    model.devices.map((device) =>
      h(
        'label',
        { class: 'switch' },
        h('input', {
          type: 'checkbox',
          checked: device.checked,
          disabled: Boolean(micRunning) || device.blocked,
          'data-mic-device': device.id,
          onChange: (event) => tick(model, device.id, event.target.checked),
        }),
        h('span', null, device.label),
        device.state ? h('span', { class: 'settings-mic-tag' }, device.state) : null,
        device.lost ? h('span', { class: 'settings-mic-tag' }, 'à réparer') : null,
      ),
    ),
  );
}

// Whether the LiveChat microphone can carry the soundboard, for the
// « Soundboard » section: `null` while its state is read (or unreadable),
// else `{ installed, disabled, endpoint, changesDone }` (on a microphone at
// least; off or in need of a repair; the microphone « Suivre ma voix »
// listens to, as the shell chose it, or `null`; how many changes of the
// component were done, each restarting the audio service).
export function micApoState() {
  const view = micView();
  if (!view || typeof view !== 'object' || view.unavailableReason === 'status_failed') {
    return null;
  }
  const devices = Array.isArray(view.devices) ? view.devices : [];
  return {
    installed: Boolean(view.available && view.installed && devices.some((device) => device && device.equipped)),
    disabled: Boolean(view.disabled || view.needsRepair),
    endpoint: view.voiceEndpoint ?? null,
    changesDone: micChangesDone,
  };
}

// `true` while the shell's view is read again: until then `micApoState` gives
// the one of the last read, maybe of the last visit.
export function micStateReading() {
  return micViewLoading();
}

export function renderMicSetup() {
  if (!micView() && !micViewLoading()) {
    queueMicrotask(loadMicSetup);
  }
  const model = micSetupModel(micView(), micPicks);
  const rows = [controlRow('État', h('span', { class: 'settings-mic-status', role: 'status' }, model.status))];
  // Every change but reading the state again restarts the sound: the
  // warning goes under the first row that offers one.
  const changes = model.actions.some((item) => item.action !== 'refresh');
  if (model.apply) {
    rows.push(
      controlRow('Équipés', [deviceList(model), model.limit ? hint(model.limit) : null, applyButton(model.apply), hint(MIC_RESTART_WARNING)]),
    );
  }
  if (model.actions.length > 0) {
    rows.push(controlRow('Composant', [...model.actions.map(actionButton), changes && !model.apply ? hint(MIC_RESTART_WARNING) : null]));
  }
  if (model.available) {
    rows.push(
      controlRow('Son de test', [
        h(
          'button',
          { class: 'btn', type: 'button', disabled: !model.canTest || micTesting || Boolean(micRunning), onClick: playTestSound },
          micTesting ? 'Lecture…' : 'Jouer dans le micro',
        ),
        hint(MIC_TEST_HINT),
      ]),
    );
  }
  return section(MIC_SECTION_TITLE, rows);
}
