// Opens each replay the shell saves (hotkey or « Sauver le replay ») in the
// montage editor, one lane per source, once the board is shown with a guild
// active and no editor or dialog open. A replay saved while the board was
// closed is taken at boot. A save the shortcut could not make is told.
//
// When to open is decided by core/recorder.js (pure, tested); this module
// talks to the shell and the editor.

import { invoke, listen } from '../core/ipc.js';
import {
  createReplayOpener,
  createReplayShell,
  REPLAY_EVENT,
  replayBlockedMessage,
  replayErrorMessage,
  replayReadiness,
  SAVE_FAILED_EVENT,
  saveFailedMessage,
} from '../core/recorder.js';
import { can, state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { openMontageFromFiles } from './editor/index.js';

// Delay before trying again while a replay waits for the board.
const RETRY_MS = 1000;

const shell = createReplayShell(invoke);

function errorCode(error) {
  return String((error && error.message) || error);
}

const opener = createReplayOpener({
  ready: () =>
    replayReadiness({
      visible: document.visibilityState === 'visible',
      guildId: state.activeGuildId,
      dialogOpen: Boolean(document.getElementById('dialog-root')?.firstElementChild),
      canAddMedia: can('addMedia'),
    }),
  load: shell.load,
  // The editor refuses files without the right to add a media: the replay
  // then waits for a guild that gives it.
  open: async (files, options) => {
    if (!can('addMedia')) {
      return false;
    }
    await openMontageFromFiles(files, options);
    return true;
  },
  discard: shell.discard,
  onError: (error) => {
    notify(replayErrorMessage(errorCode(error)), true);
    console.warn('Replay impossible à ouvrir :', error);
  },
  onBlocked: (reason) => notify(replayBlockedMessage(reason), true),
  later: (retry) => setTimeout(retry, RETRY_MS),
});

export function startRecorderReplays() {
  listen(REPLAY_EVENT, (replay) => opener.offer(replay));
  listen(SAVE_FAILED_EVENT, (payload) => notify(saveFailedMessage(payload), true));
  shell
    .take()
    .then((replay) => opener.offer(replay))
    .catch(() => {});
  document.addEventListener('visibilitychange', () => opener.retry());
  window.addEventListener('focus', () => opener.retry());
}
