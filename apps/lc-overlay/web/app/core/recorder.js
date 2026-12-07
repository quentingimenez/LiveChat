// Replay recorder (pure): the texts and choices of its settings section, the
// title and files of a saved replay, and when the board opens a replay in
// the montage editor.

import { formatBytes } from './format.js';

export const RECORDER_SECTION_TITLE = 'Enregistreur de replay';
// Announced by the shell after each save (`EVENT_RECORDER_REPLAY`).
export const REPLAY_EVENT = 'overlay://recorder-replay';
// Announced by the shell when the « sauver le replay » shortcut could not
// save (`EVENT_RECORDER_SAVE_FAILED`), with the error's code.
export const SAVE_FAILED_EVENT = 'overlay://recorder-save-failed';
// The lengths offered, within the recorder's bounds (`lc-recorder`: 5 to
// 120 s, 30 by default).
export const RECORDER_SECONDS = [5, 10, 15, 30, 45, 60, 90, 120];
export const RECORDER_HINT =
  'Le micro, la soundboard et chaque appli qui joue du son (jeu, Discord…) sont gardés en mémoire, chacun sur sa piste. Rien n’est écrit sur le disque ni envoyé tant que tu ne sauves pas.';
export const RECORDER_MIC_HINT =
  'Le micro n’est entendu que pendant qu’une appli l’utilise (Discord, OBS…), avec le composant micro de LiveChat installé.';
export const RECORDER_SAVE_HINT =
  'Ouvre dans l’éditeur de montage les pistes qui ont du son, une par source : coupe, règle les volumes, puis ajoute le résultat au board.';

// Bytes per second of the eight lanes at most: the microphone in mono and
// seven stereo lanes, 16-bit samples at 48 kHz.
const MAX_BYTES_PER_SECOND = 48_000 * 2 * (1 + 7 * 2);

const ERROR_MESSAGES = {
  disabled: 'Active d’abord l’enregistreur de replay.',
  unavailable: 'L’enregistreur de replay ne fonctionne que sous Windows.',
  nothing_heard: 'Rien à sauver : aucune source n’a fait de son pendant ce temps.',
  encoding: 'Le replay n’a pas pu être préparé.',
  unknown_replay: 'Ce replay a été remplacé par un plus récent.',
};
const FALLBACK_ERROR = 'Le replay n’a pas pu être sauvé.';
// Why a replay waits for the user, told once per replay.
const BLOCKED_MESSAGES = {
  forbidden:
    'Ton rôle ne permet pas d’ajouter un média au board de cette guilde : le replay s’ouvrira dans une guilde où tu le peux.',
};
const FALLBACK_BLOCKED = 'Le replay attend pour s’ouvrir dans l’éditeur.';

const pad = (value) => String(value).padStart(2, '0');

export function formatSeconds(seconds) {
  const minutes = Math.floor(seconds / 60);
  const rest = seconds % 60;
  if (minutes === 0) {
    return `${rest} s`;
  }
  return rest === 0 ? `${minutes} min` : `${minutes} min ${rest} s`;
}

// The lengths of the select: the usual ones, plus a valid length set by hand
// in the configuration so the select can show it.
export function recorderSecondsOptions(current) {
  const options = [...RECORDER_SECONDS];
  const valid = Number.isInteger(current) && current >= RECORDER_SECONDS[0] && current <= RECORDER_SECONDS.at(-1);
  if (valid && !options.includes(current)) {
    options.push(current);
    options.sort((a, b) => a - b);
  }
  return options;
}

export function maxMemoryBytes(seconds) {
  return seconds * MAX_BYTES_PER_SECOND;
}

export function durationHint(seconds) {
  return `Jusqu’à ${formatBytes(maxMemoryBytes(seconds))} de mémoire avec huit pistes. Changer la durée vide ce qui était gardé.`;
}

export function recorderStatusText(status) {
  if (!status || typeof status !== 'object') {
    return 'Lecture de l’état…';
  }
  if (!status.available) {
    return 'Indisponible sur ce système';
  }
  if (!status.running) {
    return 'Arrêté';
  }
  const lanes = Array.isArray(status.lanes) ? status.lanes : [];
  if (lanes.length === 0) {
    return 'En écoute · aucune source entendue pour l’instant';
  }
  const labels = lanes.map((lane) => lane.label).join(', ');
  return `En écoute : ${labels} · ${formatBytes(status.memoryBytes)} en mémoire`;
}

export function replayErrorMessage(code) {
  return Object.hasOwn(ERROR_MESSAGES, code) ? ERROR_MESSAGES[code] : FALLBACK_ERROR;
}

// Why the shortcut could not save, from the shell's `{ code }`.
export function saveFailedMessage(payload) {
  return replayErrorMessage(payload?.code);
}

export function replayBlockedMessage(reason) {
  return Object.hasOwn(BLOCKED_MESSAGES, reason) ? BLOCKED_MESSAGES[reason] : FALLBACK_BLOCKED;
}

// The settings section's two commands, and the patches of its two settings.
export function createRecorderCommands(invoke) {
  return {
    status: () => invoke('recorder_status'),
    save: () => invoke('recorder_save'),
  };
}

export const recorderEnabledPatch = (enabled) => ({ recorder: { enabled: Boolean(enabled) } });
export const recorderSecondsPatch = (seconds) => ({ recorder: { seconds: Number(seconds) } });

// One FLAC file of a replay, as the editor takes it.
export function replayFile(bytes, name) {
  return new File([bytes], name, { type: 'audio/flac' });
}

// The shell's side of a replay: the one waiting at boot, its files (one per
// lane, in lane order, read one at a time) and their release once read.
export function createReplayShell(invoke, makeFile = replayFile) {
  return {
    take: () => invoke('recorder_take_replay'),
    async load(replay) {
      const buffers = [];
      for (let index = 0; index < replay.tracks.length; index += 1) {
        buffers.push(await invoke('recorder_replay_track', { payload: { id: replay.id, index } }));
      }
      return replayFiles(replay, buffers, makeFile);
    },
    discard: (id) => invoke('recorder_discard_replay', { payload: { id } }),
  };
}

// Whether a replay may open in the editor now: `true`; `false` to wait
// without a word (board hidden, no guild active, an editor or a dialog
// already open); or the reason the user is told once while the replay waits
// (`forbidden`: the active guild does not let them add a media, which the
// editor needs to save the montage).
export function replayReadiness({ visible, guildId, dialogOpen, canAddMedia }) {
  if (!visible || !guildId || dialogOpen) {
    return false;
  }
  return canAddMedia ? true : 'forbidden';
}

export function replayTitle(savedAtMs) {
  const date = new Date(savedAtMs);
  if (!Number.isFinite(date.getTime())) {
    return 'Replay';
  }
  return `Replay du ${pad(date.getDate())}/${pad(date.getMonth() + 1)} à ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

export function isReplayInfo(value) {
  return Boolean(
    value &&
      Number.isInteger(value.id) &&
      value.id >= 0 &&
      Array.isArray(value.tracks) &&
      value.tracks.length > 0 &&
      value.tracks.every((track) => track && typeof track.fileName === 'string' && typeof track.label === 'string'),
  );
}

// The files of a replay, one per lane in lane order, and the label of each
// (the montage lane's name). `makeFile(bytes, name)` builds a File.
export function replayFiles(info, buffers, makeFile) {
  if (buffers.length !== info.tracks.length) {
    throw new Error(`Replay incomplet : ${buffers.length} fichier(s) sur ${info.tracks.length}.`);
  }
  return {
    files: info.tracks.map((track, index) => makeFile(buffers[index], track.fileName)),
    labels: info.tracks.map((track) => track.label),
  };
}

// Opens each saved replay once in the montage editor, the newest first, only
// when `ready()` says so (see `replayReadiness`): a save made during a game
// waits for the board instead of taking the focus. `load` reads the files
// from the shell, `open` hands them to the editor (`false` when it did not
// open them: the replay waits again), `discard` frees them in the shell once
// the editor has them, `onBlocked(reason)` tells the user once per replay
// why it waits, `later(fn)` calls back to try again while a replay waits.
export function createReplayOpener({ ready, load, open, discard, onError, onBlocked, later }) {
  const seen = new Set();
  const told = new Set();
  let waiting = null;
  let busy = false;
  let scheduled = false;

  // The files are dropped from the shell once read; if that fails, the next
  // save replaces them anyway.
  async function release(id) {
    try {
      await discard(id);
    } catch {
      // Nothing to tell the user.
    }
  }

  function tryLater() {
    if (!scheduled) {
      scheduled = true;
      later(() => {
        scheduled = false;
        return attempt();
      });
    }
  }

  async function attempt() {
    if (busy || !waiting) {
      return;
    }
    const readiness = ready();
    if (readiness !== true) {
      if (typeof readiness === 'string' && !told.has(waiting.id)) {
        told.add(waiting.id);
        onBlocked(readiness);
      }
      tryLater();
      return;
    }
    const replay = waiting;
    waiting = null;
    busy = true;
    seen.add(replay.id);
    let opened = true;
    try {
      const { files, labels } = await load(replay);
      try {
        opened = (await open(files, { labels, title: replayTitle(replay.savedAtMs) })) !== false;
      } finally {
        if (opened) {
          await release(replay.id);
        }
      }
    } catch (error) {
      onError(error);
    } finally {
      busy = false;
    }
    if (!opened && !waiting) {
      // Not opened, and nothing newer came: it waits again.
      waiting = replay;
      tryLater();
      return;
    }
    await attempt();
  }

  return {
    offer(replay) {
      if (!isReplayInfo(replay) || seen.has(replay.id)) {
        return Promise.resolve();
      }
      if (!waiting || replay.id > waiting.id) {
        waiting = replay;
      }
      return attempt();
    },
    retry: attempt,
    waiting: () => waiting,
  };
}
