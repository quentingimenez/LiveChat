// « Micro (soundboard) » section of the device settings page: picks the
// microphone the soundboard plays into, installs, repairs, moves, disables
// or removes the LiveChat microphone component (one UAC prompt each, done by
// the shell's elevated helper) and plays a test chime into the microphone.
//
// What the section shows comes from core/mic-setup.js (pure, tested); this
// module holds the state and talks to the shell.

import { h } from '../core/dom.js';
import { invoke } from '../core/ipc.js';
import { MIC_RESTART_WARNING, MIC_SECTION_TITLE, MIC_TEST_HINT, micSetupModel, runMessage, testMessage } from '../core/mic-setup.js';
import { state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { controlRow, hint, section } from './settings.js';
import { renderView } from './view.js';

let micView = null;
let micLoading = false;
let micRunning = null;
let micTesting = false;
let micSelected = null;

function repaint() {
  if (state.page === 'settings') {
    renderView();
  }
}

// A microphone picked in the list but not applied does not outlive the visit:
// the page opens on the one the component is on.
export function forgetMicPick() {
  micSelected = null;
}

// Reads the shell's view again (on opening the page, and after a change).
export async function loadMicSetup() {
  if (micLoading) {
    return;
  }
  micLoading = true;
  try {
    micView = await invoke('mic_setup_status');
  } catch (error) {
    micView = { available: false, unavailableReason: 'status_failed', devices: [] };
    console.warn('État du micro illisible :', error);
  } finally {
    micLoading = false;
  }
  repaint();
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
    const payload = item.endpoint ? { action: item.action, endpoint: item.endpoint } : { action: item.action };
    const response = await invoke('mic_setup_run', { payload });
    if (response && response.view) {
      micView = response.view;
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

function deviceSelect(model) {
  const select = h(
    'select',
    {
      id: 'settings-mic-device',
      class: 'field is-long',
      disabled: Boolean(micRunning),
      onChange: (event) => {
        micSelected = event.target.value;
        repaint();
      },
    },
    model.devices.map((device) => h('option', { value: device.id }, device.label)),
  );
  select.value = model.selectedId || '';
  return select;
}

// Whether the LiveChat microphone can carry the soundboard, for the
// « Soundboard » section: `null` while its state is read (or unreadable),
// else `{ installed, disabled, endpoint }` (off or in need of a repair; the
// microphone it is on, or `null`).
export function micApoState() {
  if (!micView || typeof micView !== 'object' || micView.unavailableReason === 'status_failed') {
    return null;
  }
  return {
    installed: Boolean(micView.available && micView.installed),
    disabled: Boolean(micView.disabled || micView.needsRepair),
    endpoint: typeof micView.endpoint === 'string' ? micView.endpoint : null,
  };
}

// `true` while the shell's view is read again: until then `micApoState` gives
// the one of the last read, maybe of the last visit.
export function micStateReading() {
  return micLoading;
}

export function renderMicSetup() {
  if (!micView && !micLoading) {
    queueMicrotask(loadMicSetup);
  }
  const model = micSetupModel(micView, micSelected);
  const rows = [controlRow('État', h('span', { class: 'settings-mic-status', role: 'status' }, model.status))];
  if (model.devices.length > 0) {
    rows.push(controlRow('Micro', deviceSelect(model), 'settings-mic-device'));
  }
  if (model.actions.length > 0) {
    const needsWarning = model.actions.some((item) => item.action !== 'refresh');
    rows.push(controlRow('Composant', [...model.actions.map(actionButton), needsWarning ? hint(MIC_RESTART_WARNING) : null]));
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
