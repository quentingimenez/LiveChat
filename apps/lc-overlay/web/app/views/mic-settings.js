// « Micro (soundboard) » section of the device settings page: one box per
// microphone the soundboard plays into, « Appliquer » to set the LiveChat
// microphone component on exactly the ticked ones (one UAC prompt and one
// audio restart for all the changes, done by the shell's elevated helper),
// repair, disable or remove it, and a test chime into the microphones.
//
// What the section shows comes from core/mic-setup.js (pure, tested); the
// state the shell reports is shared with the Soundboard tab
// (core/mic-state.js); this module holds the ticks and talks to the shell.
//
// The microphones, one a line: the ones the component is on above, always
// shown; the others in a panel under them, folded until opened. With none
// on, they all show in one list, no panel. Both follow the state applied,
// not the ticks: a tick moves nothing until « Appliquer ».
//
// While a change runs, the section keeps the state and the ticks it started
// from, every control off, the panel as open or folded as it was: the
// shell's state read meanwhile is unreadable (the helper holds the
// registry, the audio service restarts), and the page must not move, what
// the line above the microphones said included. What the run does, then
// what it did, shows beside the button clicked (« Appliquer », or the
// component's ones), in a room kept from the start; what is wrong, and
// what the run's check found, on the line above the microphones, hidden
// while nothing is. Once the run ends, only its new state changes the
// page: a run that fails leaves what the last check found.

import { h, icon, registerIcons } from '../core/dom.js';
import { invoke, listen } from '../core/ipc.js';
import {
  MIC_RESTART_WARNING,
  MIC_SECTION_TITLE,
  MIC_TEST_HINT,
  micSetupModel,
  progressText,
  runMessage,
  testMessage,
} from '../core/mic-setup.js';
import { loadMicView, micView, micViewLoading, onMicView, setMicView } from '../core/mic-state.js';
import { state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { controlRow, hint, section } from './settings.js';
import { renderView } from './view.js';

// The change running: `{ action, phase, view, picks, from, notes }`, the
// view and ticks it started from, the line of its button (`apply`, «
// Appliquer »; `component`, the component's buttons), and what the last
// check found, above the microphones when it started; null when none runs.
let micRunning = null;
// What the last change did (`runMessage`, with `from`): beside its button,
// and what its check found above the microphones, until the next tick,
// visit or change that succeeds.
let micResult = null;
let micTesting = false;
// Changes of the component done: each restarted the audio service, which
// ends every capture stream open before it (the level meter's too).
let micChangesDone = 0;
// The IDs ticked in the list, or null while it follows the shell's view.
let micPicks = null;
// Whether the panel of the other microphones is open, as opened or folded
// during the visit; folded until then.
let micOthersOpen = false;

const OTHERS_ID = 'settings-mic-others';

registerIcons({ unfold: 'M9 6l6 6-6 6' });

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

// The shell tells each step of the change running (`{ phase }`).
listen('overlay://mic-setup-progress', (payload) => {
  if (micRunning && payload && typeof payload.phase === 'string') {
    micRunning.phase = payload.phase;
    repaint();
  }
});

// Ticks left unapplied do not outlive the visit: the page opens on the
// microphones the component is on.
export function forgetMicPick() {
  micPicks = null;
  micResult = null;
  micOthersOpen = false;
}

// Reads the shell's view again (on opening the page, and after a change).
export function loadMicSetup() {
  return loadMicView();
}

// Tells what a change started from the line `from` did: on the page while
// it shows, in a toast once it is left.
function tell(message, from) {
  if (settingsShows()) {
    micResult = { ...message, from };
  } else {
    notify(message.text, message.error);
  }
}

async function runMicAction(item, from) {
  if (micRunning) {
    return;
  }
  if (item.action === 'refresh') {
    micResult = null;
    loadMicSetup();
    return;
  }
  const before = micView();
  const shown = micResult ? micResult.notes : [];
  micRunning = { action: item.action, phase: 'consent', view: before, picks: micPicks, from, notes: shown };
  micResult = null;
  repaint();
  try {
    const payload = item.endpoints ? { action: item.action, endpoints: item.endpoints } : { action: item.action };
    const response = await invoke('mic_setup_run', { payload });
    micRunning = null;
    if (response && response.ok) {
      micPicks = null;
      micChangesDone += 1;
    }
    tell(runMessage(item.action, response, before, item.endpoints, shown), from);
    if (response && response.view) {
      setMicView(response.view);
    } else {
      loadMicSetup();
    }
  } catch (error) {
    micRunning = null;
    tell(runMessage(item.action, null, before, item.endpoints, shown), from);
    loadMicSetup();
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

// The labels stay as they are while a change runs: the text beside them
// says what it does.
function actionButton(item) {
  const classes = ['btn'];
  if (item.primary) {
    classes.push('is-primary');
  }
  if (item.danger) {
    classes.push('is-quiet', 'is-danger');
  }
  return h(
    'button',
    {
      class: classes.join(' '),
      type: 'button',
      disabled: Boolean(micRunning),
      'aria-busy': micRunning && micRunning.action === item.action ? 'true' : null,
      'data-mic-action': item.action,
      onClick: () => runMicAction(item, 'component'),
    },
    item.label,
  );
}

function applyButton(apply) {
  return h(
    'button',
    {
      class: apply.primary ? 'btn is-primary' : 'btn',
      type: 'button',
      disabled: !apply.enabled || Boolean(micRunning),
      'aria-busy': micRunning && micRunning.action === apply.run.action ? 'true' : null,
      'data-mic-apply': '',
      onClick: () => runMicAction(apply.run, 'apply'),
    },
    apply.label,
  );
}

function tick(model, id, checked) {
  const ticked = model.devices.filter((device) => device.checked).map((device) => device.id);
  micPicks = checked ? [...ticked.filter((known) => known !== id), id] : ticked.filter((known) => known !== id);
  micResult = null;
  repaint();
}

function deviceRow(model, device) {
  return h(
    'label',
    { class: device.refused ? 'settings-mic-device is-refused' : 'settings-mic-device' },
    h('input', {
      type: 'checkbox',
      checked: device.checked,
      disabled: Boolean(micRunning) || device.blocked,
      'data-mic-device': device.id,
      onChange: (event) => tick(model, device.id, event.target.checked),
    }),
    h(
      'span',
      { class: 'settings-mic-text' },
      h('span', { class: 'settings-mic-name' }, device.name),
      device.tags.map((tag) => h('span', { class: 'settings-mic-tag' }, tag)),
    ),
  );
}

function deviceGroup(model, devices, props) {
  return h(
    'div',
    { class: 'settings-mic-list', role: 'group', 'aria-disabled': micRunning ? 'true' : null, ...props },
    devices.map((device) => deviceRow(model, device)),
  );
}

function toggleOthers() {
  micOthersOpen = !micOthersOpen;
  repaint();
  // The page is drawn again, the toggle with it: it keeps the focus.
  document.querySelector('.settings-mic-more').focus();
}

// The microphones the component is on, then the panel of the others; with
// none on, all of them in one list.
function deviceLists(model) {
  const above = model.devices.filter((device) => device.applied);
  const others = model.devices.filter((device) => !device.applied);
  if (above.length === 0) {
    return h('div', { class: 'settings-mic-devices' }, deviceGroup(model, others, {}));
  }
  return h(
    'div',
    { class: 'settings-mic-devices' },
    deviceGroup(model, above, { 'aria-label': 'Micros équipés' }),
    others.length > 0
      ? h(
          'div',
          { class: 'settings-mic-others' },
          h(
            'button',
            {
              class: 'settings-mic-more',
              type: 'button',
              disabled: Boolean(micRunning),
              'aria-expanded': String(micOthersOpen),
              'aria-controls': OTHERS_ID,
              onClick: toggleOthers,
            },
            icon('unfold'),
            `Autres micros (${others.length})`,
          ),
          deviceGroup(model, others, { id: OTHERS_ID, 'aria-label': 'Autres micros', hidden: !micOthersOpen }),
        )
      : null,
  );
}

// What is wrong, above the microphones: the state's, or what the last
// change's check found; hidden when nothing is. It stays as it was while
// a change runs.
function problemsLine(model) {
  let notes = micResult ? micResult.notes : [];
  if (micRunning) {
    notes = micRunning.notes;
  }
  const text = notes.join(' ') || model.status;
  return h('p', { class: 'settings-mic-status', role: 'status', hidden: !text }, text);
}

// Beside the buttons of the line `from`: what the change started there
// does, then what it did; empty otherwise, its room kept.
function feedback(from) {
  let text = null;
  let tone = null;
  if (micRunning) {
    if (micRunning.from === from) {
      text = progressText(micRunning.action, micRunning.phase);
      tone = 'busy';
    }
  } else if (micResult && micResult.from === from && micResult.result) {
    text = micResult.result;
    tone = micResult.error ? 'error' : 'done';
  }
  return h(
    'p',
    {
      class: 'settings-mic-feedback',
      role: 'status',
      'data-for': from,
      'data-tone': tone,
      'aria-busy': tone === 'busy' ? 'true' : null,
      title: text,
    },
    h('span', {}, text),
  );
}

// The buttons of the line `from`, then what a change started there says.
function actLine(buttons, from) {
  return h('div', { class: 'settings-mic-act' }, buttons, feedback(from));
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
  // While a change runs, the state and the ticks it started from.
  const model = micRunning ? micSetupModel(micRunning.view, micRunning.picks) : micSetupModel(micView(), micPicks);
  // The state and the microphones on one row: what is wrong, the lists,
  // « Appliquer ».
  const stateRow = [problemsLine(model)];
  if (model.apply) {
    stateRow.push(
      deviceLists(model),
      model.limit ? hint(model.limit) : null,
      actLine([applyButton(model.apply)], 'apply'),
      hint(MIC_RESTART_WARNING),
    );
  }
  const rows = [controlRow('État', stateRow)];
  // Every change but reading the state again restarts the sound: the
  // warning goes under the first row that offers one.
  const changes = model.actions.some((item) => item.action !== 'refresh');
  if (model.actions.length > 0) {
    rows.push(
      controlRow('Composant', [actLine(model.actions.map(actionButton), 'component'), changes && !model.apply ? hint(MIC_RESTART_WARNING) : null]),
    );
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
