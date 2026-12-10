// Replay recorder of the board (core/recorder.js and its two views).
// Protects the lengths offered (the recorder's bounds, a length set by hand
// kept), the memory announced, the status line in each state, a message of
// its own for every save error, the title and files of a replay (one file
// and one label per lane, in lane order), and when a saved replay opens in
// the montage editor: only once the board is shown, a guild is active and
// nothing is open over it, once per replay, the newest one, its files
// dropped from the shell once the editor has them, a replay the editor
// refused waiting again and the reason told once; the shell's commands
// with their payloads, which the shell must declare, and its two events
// (a replay saved, a save the shortcut could not make).

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { formatBytes } from '../../web/app/core/format.js';
import {
  createRecorderCommands,
  createReplayOpener,
  createReplayShell,
  durationHint,
  formatSeconds,
  isReplayInfo,
  maxMemoryBytes,
  RECORDER_HINT,
  RECORDER_MIC_HINT,
  RECORDER_SAVE_HINT,
  RECORDER_SECONDS,
  RECORDER_SECTION_TITLE,
  recorderEnabledPatch,
  recorderSecondsOptions,
  recorderSecondsPatch,
  recorderStatusText,
  REPLAY_EVENT,
  replayBlockedMessage,
  replayErrorMessage,
  replayFile,
  replayFiles,
  replayReadiness,
  replayTitle,
  SAVE_FAILED_EVENT,
  saveFailedMessage,
} from '../../web/app/core/recorder.js';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');
const readRepo = (path) => readFileSync(new URL(`../../../../${path}`, import.meta.url), 'utf8');

function rustConstant(name) {
  const match = new RegExp(`pub const ${name}: u32 = (\\d+);`).exec(readRepo('crates/lc-recorder/src/lib.rs'));
  assert.ok(match, name);
  return Number(match[1]);
}

function info(changes = {}) {
  return {
    id: 4,
    savedAtMs: new Date(2026, 11, 7, 21, 4, 30).getTime(),
    tracks: [
      { lane: 'A1', label: 'Micro', fileName: 'A1-Micro.flac', seconds: 30, bytes: 3 },
      { lane: 'A3', label: 'Discord', fileName: 'A3-Discord.flac', seconds: 30, bytes: 5 },
    ],
    ...changes,
  };
}

test('the lengths offered stay within the recorder bounds, in order', () => {
  assert.deepEqual(RECORDER_SECONDS, [5, 10, 15, 30, 45, 60, 90, 120]);
  assert.equal(RECORDER_SECONDS[0], rustConstant('MIN_SECONDS'));
  assert.equal(RECORDER_SECONDS.at(-1), rustConstant('MAX_SECONDS'));
  assert.ok(RECORDER_SECONDS.includes(rustConstant('DEFAULT_SECONDS')));
});

test('a length set by hand is offered among the others', () => {
  assert.deepEqual(recorderSecondsOptions(30), RECORDER_SECONDS);
  assert.deepEqual(recorderSecondsOptions(20), [5, 10, 15, 20, 30, 45, 60, 90, 120]);
  assert.deepEqual(recorderSecondsOptions(121), RECORDER_SECONDS);
  assert.deepEqual(recorderSecondsOptions(4), RECORDER_SECONDS);
  assert.deepEqual(recorderSecondsOptions(12.5), RECORDER_SECONDS);
  assert.deepEqual(recorderSecondsOptions(undefined), RECORDER_SECONDS);
  // The list itself never changes.
  recorderSecondsOptions(20).push(1);
  assert.equal(RECORDER_SECONDS.length, 8);
});

test('lengths read in seconds and minutes', () => {
  assert.equal(formatSeconds(5), '5 s');
  assert.equal(formatSeconds(45), '45 s');
  assert.equal(formatSeconds(60), '1 min');
  assert.equal(formatSeconds(90), '1 min 30 s');
  assert.equal(formatSeconds(120), '2 min');
  assert.equal(formatSeconds(61), '1 min 1 s');
});

test('the memory announced is the most the recorder may take', () => {
  // Eight lanes at most: the microphone in mono, seven in stereo, 16 bits.
  const at120 = maxMemoryBytes(120);
  assert.ok(at120 > 170e6 && at120 < 175e6, String(at120));
  assert.equal(maxMemoryBytes(30) * 4, at120);
  assert.equal(maxMemoryBytes(5) * 24, at120);
  const text = durationHint(120);
  assert.ok(text.includes(formatBytes(at120)), text);
  assert.ok(/vide/.test(text), text);
  assert.notEqual(durationHint(30), text);
});

test('the status line says what the recorder keeps', () => {
  assert.equal(recorderStatusText(null), 'Lecture de l’état…');
  assert.equal(recorderStatusText('arrêté'), 'Lecture de l’état…');
  assert.equal(recorderStatusText({ available: false, running: false }), 'Indisponible sur ce système');
  assert.equal(recorderStatusText({ available: true, running: false, lanes: [] }), 'Arrêté');
  assert.equal(
    recorderStatusText({ available: true, running: true, lanes: [], memoryBytes: 0 }),
    'En écoute · aucune source entendue pour l’instant',
  );
  assert.equal(
    recorderStatusText({ available: true, running: true, memoryBytes: 0 }),
    'En écoute · aucune source entendue pour l’instant',
  );
  const text = recorderStatusText({
    available: true,
    running: true,
    seconds: 30,
    memoryBytes: 23_000_000,
    lanes: [
      { lane: 'A1', label: 'Micro' },
      { lane: 'A3', label: 'Discord' },
    ],
  });
  assert.equal(text, `En écoute : Micro, Discord · ${formatBytes(23_000_000)} en mémoire`);
});

test('every save error has a message of its own', () => {
  const codes = ['disabled', 'unavailable', 'nothing_heard', 'encoding', 'unknown_replay'];
  const messages = codes.map(replayErrorMessage);
  assert.equal(new Set(messages).size, codes.length);
  for (const message of messages) {
    assert.ok(message.length > 10 && message.endsWith('.'), message);
  }
  const fallback = replayErrorMessage('boom');
  assert.ok(!messages.includes(fallback));
  assert.ok(fallback.length > 10 && fallback.endsWith('.'), fallback);
  assert.equal(replayErrorMessage(undefined), fallback);
  assert.match(replayErrorMessage('disabled'), /Active/);
  assert.match(replayErrorMessage('nothing_heard'), /son/);
});

test('a save the shortcut could not make says why', () => {
  for (const code of ['disabled', 'unavailable', 'nothing_heard', 'encoding']) {
    assert.equal(saveFailedMessage({ code }), replayErrorMessage(code), code);
  }
  // A payload the shell would never send still says the save failed.
  const fallback = replayErrorMessage('boom');
  for (const payload of [null, undefined, {}, 'disabled', { code: 7 }, { code: 'toString' }]) {
    assert.equal(saveFailedMessage(payload), fallback, JSON.stringify(payload));
  }
});

test('a replay is titled by the moment it was saved', () => {
  assert.equal(replayTitle(new Date(2026, 11, 7, 21, 4, 30).getTime()), 'Replay du 07/12 à 21:04');
  assert.equal(replayTitle(new Date(2027, 0, 31, 9, 59).getTime()), 'Replay du 31/01 à 09:59');
  assert.equal(replayTitle(Number.NaN), 'Replay');
  assert.equal(replayTitle(undefined), 'Replay');
});

test('only a well-formed replay is accepted', () => {
  assert.equal(isReplayInfo(info()), true);
  assert.equal(isReplayInfo(info({ id: 0 })), true);
  for (const bad of [
    null,
    'replay',
    info({ id: -1 }),
    info({ id: 1.5 }),
    info({ id: '4' }),
    info({ tracks: [] }),
    info({ tracks: 'x' }),
    info({ tracks: [{ label: 'Micro' }] }),
    info({ tracks: [{ fileName: 'A1.flac', label: 7 }] }),
    info({ tracks: [info().tracks[0], { label: 'Jeu' }] }),
  ]) {
    assert.equal(isReplayInfo(bad), false, JSON.stringify(bad));
  }
});

test('each lane of a replay becomes a named file with its label', () => {
  const made = [];
  const { files, labels } = replayFiles(info(), ['one', 'three'], (bytes, name) => {
    made.push([bytes, name]);
    return { name };
  });
  assert.deepEqual(made, [
    ['one', 'A1-Micro.flac'],
    ['three', 'A3-Discord.flac'],
  ]);
  assert.deepEqual(files, [{ name: 'A1-Micro.flac' }, { name: 'A3-Discord.flac' }]);
  assert.deepEqual(labels, ['Micro', 'Discord']);
  assert.throws(() => replayFiles(info(), ['one'], () => ({})), /fichier/);
});

// An opener whose hooks record what they are called with. `hooks.visible`
// is what `ready()` answers (`true`, `false` or a reason).
function harness({ ready = true, load, open, discard } = {}) {
  const calls = [];
  const errors = [];
  const blocked = [];
  const scheduled = [];
  const hooks = {
    visible: ready,
    ready: () => hooks.visible,
    load: async (replay) => {
      calls.push(['load', replay.id]);
      if (load) {
        return load(replay);
      }
      return { files: replay.tracks.map((track) => track.fileName), labels: replay.tracks.map((track) => track.label) };
    },
    open: async (files, options) => {
      calls.push(['open', files, options]);
      if (open) {
        return open();
      }
      return undefined;
    },
    discard: async (id) => {
      calls.push(['discard', id]);
      if (discard) {
        await discard();
      }
    },
    onError: (error) => errors.push(String(error.message || error)),
    onBlocked: (reason) => blocked.push(reason),
    later: (fn) => scheduled.push(fn),
  };
  const opener = createReplayOpener(hooks);
  return { opener, calls, errors, blocked, scheduled, hooks };
}

test('a replay opens in the editor at once when the board is ready', async () => {
  const { opener, calls, errors } = harness();
  await opener.offer(info());
  assert.deepEqual(calls, [
    ['load', 4],
    ['open', ['A1-Micro.flac', 'A3-Discord.flac'], { labels: ['Micro', 'Discord'], title: 'Replay du 07/12 à 21:04' }],
    ['discard', 4],
  ]);
  assert.deepEqual(errors, []);
  assert.equal(opener.waiting(), null);
});

test('a replay waits for the board to be shown, then opens once', async () => {
  const { opener, calls, scheduled, hooks } = harness({ ready: false });
  await opener.offer(info());
  assert.deepEqual(calls, []);
  assert.equal(opener.waiting().id, 4);
  // One retry is scheduled, not one per attempt.
  await opener.retry();
  assert.equal(scheduled.length, 1);
  // Still hidden when it comes: the next one is scheduled.
  await scheduled[0]();
  assert.equal(scheduled.length, 2);
  assert.deepEqual(calls, []);
  hooks.visible = true;
  await scheduled[1]();
  assert.deepEqual(
    calls.map((call) => call[0]),
    ['load', 'open', 'discard'],
  );
  await opener.retry();
  await opener.offer(info());
  assert.equal(calls.length, 3);
});

test('a replay announced twice opens once', async () => {
  const { opener, calls } = harness();
  await Promise.all([opener.offer(info()), opener.offer(info())]);
  await opener.offer(info());
  assert.equal(calls.filter((call) => call[0] === 'open').length, 1);
});

test('the newest replay waiting wins', async () => {
  const { opener, calls, hooks } = harness({ ready: false });
  await opener.offer(info({ id: 4 }));
  await opener.offer(info({ id: 6 }));
  await opener.offer(info({ id: 5 }));
  assert.equal(opener.waiting().id, 6);
  hooks.visible = true;
  await opener.retry();
  assert.deepEqual(
    calls.filter((call) => call[0] === 'load'),
    [['load', 6]],
  );
});

test('a replay announced while another opens follows it', async () => {
  let release;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const { opener, calls } = harness({ open: () => gate });
  const first = opener.offer(info({ id: 4 }));
  await Promise.resolve();
  const second = opener.offer(info({ id: 5 }));
  release();
  await first;
  await second;
  // No retry needed: the second one follows on its own.
  assert.deepEqual(
    calls.filter((call) => call[0] !== 'open'),
    [
      ['load', 4],
      ['discard', 4],
      ['load', 5],
      ['discard', 5],
    ],
  );
});

test('a replay whose files cannot be read is reported and kept by the shell', async () => {
  const { opener, calls, errors } = harness({
    load: () => {
      throw new Error('unknown_replay');
    },
  });
  await opener.offer(info());
  assert.deepEqual(errors, ['unknown_replay']);
  assert.deepEqual(calls, [['load', 4]]);
  // The opener is free again for the next one.
  await opener.offer(info({ id: 7 }));
  assert.equal(calls.filter((call) => call[0] === 'load').length, 2);
});

test('the shell drops the files once read, even if the editor fails', async () => {
  const { opener, calls, errors } = harness({
    open: () => {
      throw new Error('editor');
    },
  });
  await opener.offer(info());
  assert.deepEqual(
    calls.map((call) => call[0]),
    ['load', 'open', 'discard'],
  );
  assert.deepEqual(errors, ['editor']);
});

test('a failure to drop the files in the shell is not reported', async () => {
  const { opener, calls, errors } = harness({
    discard: () => {
      throw new Error('gone');
    },
  });
  await opener.offer(info());
  assert.deepEqual(errors, []);
  await opener.offer(info({ id: 9 }));
  assert.equal(calls.filter((call) => call[0] === 'open').length, 2);
});

test('a malformed announcement is ignored', async () => {
  const { opener, calls } = harness();
  await opener.offer(null);
  await opener.offer(info({ tracks: [] }));
  assert.deepEqual(calls, []);
  assert.equal(opener.waiting(), null);
});

test('the section texts say what is captured and that nothing leaves before a save', () => {
  assert.equal(RECORDER_SECTION_TITLE, 'Enregistreur de replay');
  assert.match(RECORDER_HINT, /micro/i);
  assert.match(RECORDER_HINT, /soundboard/i);
  assert.match(RECORDER_HINT, /appli/);
  assert.match(RECORDER_HINT, /mémoire/);
  // The default microphone is heard all along, used by an application or not.
  assert.match(RECORDER_MIC_HINT, /micro par défaut de Windows/);
  assert.doesNotMatch(RECORDER_MIC_HINT, /pendant qu’une appli/);
  assert.match(RECORDER_SAVE_HINT, /éditeur/);
});

test('a replay the editor did not open waits again, its files kept by the shell', async () => {
  let opens = 0;
  const { opener, calls, scheduled, errors } = harness({ open: () => (opens++ === 0 ? false : undefined) });
  await opener.offer(info());
  assert.deepEqual(
    calls.map((call) => call[0]),
    ['load', 'open'],
  );
  assert.equal(opener.waiting().id, 4);
  assert.equal(scheduled.length, 1);
  await scheduled[0]();
  assert.deepEqual(
    calls.map((call) => call[0]),
    ['load', 'open', 'load', 'open', 'discard'],
  );
  assert.equal(opener.waiting(), null);
  assert.deepEqual(errors, []);
});

test('a replay the editor did not open gives way to a newer one', async () => {
  let release;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const { opener, calls } = harness({ open: () => gate.then(() => false) });
  const first = opener.offer(info({ id: 4 }));
  await Promise.resolve();
  const second = opener.offer(info({ id: 5 }));
  release();
  await first;
  await second;
  assert.deepEqual(
    calls.filter((call) => call[0] === 'load'),
    [
      ['load', 4],
      ['load', 5],
    ],
  );
  assert.equal(opener.waiting().id, 5);
});

test('why a replay waits is told once per replay', async () => {
  const { opener, calls, blocked, scheduled, hooks } = harness({ ready: 'forbidden' });
  await opener.offer(info({ id: 4 }));
  await opener.retry();
  await scheduled[0]();
  assert.deepEqual(blocked, ['forbidden']);
  assert.deepEqual(calls, []);
  // A newer replay is told again.
  await opener.offer(info({ id: 5 }));
  assert.deepEqual(blocked, ['forbidden', 'forbidden']);
  // Waiting in silence tells nothing.
  hooks.visible = false;
  await opener.offer(info({ id: 6 }));
  assert.equal(blocked.length, 2);
  hooks.visible = true;
  await opener.retry();
  assert.deepEqual(
    calls.map((call) => call[0]),
    ['load', 'open', 'discard'],
  );
});

test('a replay opens only on a shown board, a guild active, nothing open over it', () => {
  const ready = { visible: true, guildId: 'g1', dialogOpen: false, canAddMedia: true };
  assert.equal(replayReadiness(ready), true);
  assert.equal(replayReadiness({ ...ready, visible: false }), false);
  assert.equal(replayReadiness({ ...ready, guildId: null }), false);
  assert.equal(replayReadiness({ ...ready, guildId: '' }), false);
  assert.equal(replayReadiness({ ...ready, dialogOpen: true }), false);
  assert.equal(replayReadiness({ ...ready, canAddMedia: false }), 'forbidden');
  // Hidden or covered, the missing right is told once the board is free.
  assert.equal(replayReadiness({ ...ready, visible: false, canAddMedia: false }), false);
  assert.equal(replayReadiness({ ...ready, dialogOpen: true, canAddMedia: false }), false);
});

test('a replay waiting for the right to add a media says so', () => {
  const forbidden = replayBlockedMessage('forbidden');
  assert.match(forbidden, /rôle/);
  assert.match(forbidden, /guilde/);
  const fallback = replayBlockedMessage('other');
  assert.notEqual(fallback, forbidden);
  assert.ok(fallback.length > 10 && fallback.endsWith('.'), fallback);
  assert.equal(replayBlockedMessage(undefined), fallback);
});

// A shell whose commands answer from `answers` and are recorded.
function fakeInvoke(answers = {}) {
  const calls = [];
  const invoke = async (command, args) => {
    calls.push(args === undefined ? [command] : [command, args]);
    const answer = answers[command];
    return typeof answer === 'function' ? answer(args) : answer;
  };
  return { invoke, calls };
}

test('a replay is read from the shell one file at a time, then released', async () => {
  const { invoke, calls } = fakeInvoke({
    recorder_take_replay: info(),
    recorder_replay_track: ({ payload }) => `bytes-${payload.index}`,
    recorder_discard_replay: true,
  });
  const shell = createReplayShell(invoke, (bytes, name) => ({ bytes, name }));
  assert.deepEqual(await shell.take(), info());
  const { files, labels } = await shell.load(info());
  assert.deepEqual(files, [
    { bytes: 'bytes-0', name: 'A1-Micro.flac' },
    { bytes: 'bytes-1', name: 'A3-Discord.flac' },
  ]);
  assert.deepEqual(labels, ['Micro', 'Discord']);
  assert.equal(await shell.discard(4), true);
  assert.deepEqual(calls, [
    ['recorder_take_replay'],
    ['recorder_replay_track', { payload: { id: 4, index: 0 } }],
    ['recorder_replay_track', { payload: { id: 4, index: 1 } }],
    ['recorder_discard_replay', { payload: { id: 4 } }],
  ]);
});

test('a file the shell no longer has stops the reading', async () => {
  const { invoke, calls } = fakeInvoke({
    recorder_replay_track: ({ payload }) => {
      if (payload.index === 1) {
        throw new Error('unknown_replay');
      }
      return 'bytes';
    },
  });
  await assert.rejects(createReplayShell(invoke).load(info()), /unknown_replay/);
  assert.equal(calls.length, 2);
});

test('the files of a replay are FLAC files named after their lane', async () => {
  const file = replayFile(new Uint8Array([0x66, 0x4c, 0x61, 0x43]), 'A3-Discord.flac');
  assert.ok(file instanceof File);
  assert.equal(file.name, 'A3-Discord.flac');
  assert.equal(file.type, 'audio/flac');
  assert.deepEqual([...new Uint8Array(await file.arrayBuffer())], [0x66, 0x4c, 0x61, 0x43]);
  // The shell's reader builds them by default.
  const { invoke } = fakeInvoke({ recorder_replay_track: new Uint8Array([1, 2]) });
  const { files } = await createReplayShell(invoke).load(info());
  assert.ok(files.every((each) => each instanceof File && each.type === 'audio/flac'));
});

test('the settings section asks the shell for its state and saves through it', async () => {
  const { invoke, calls } = fakeInvoke({ recorder_status: { running: false }, recorder_save: info() });
  const commands = createRecorderCommands(invoke);
  assert.deepEqual(await commands.status(), { running: false });
  assert.deepEqual(await commands.save(), info());
  assert.deepEqual(calls, [['recorder_status'], ['recorder_save']]);
  assert.deepEqual(recorderEnabledPatch(true), { recorder: { enabled: true } });
  assert.deepEqual(recorderEnabledPatch(false), { recorder: { enabled: false } });
  assert.deepEqual(recorderEnabledPatch(undefined), { recorder: { enabled: false } });
  // A select gives its value as text.
  assert.deepEqual(recorderSecondsPatch('90'), { recorder: { seconds: 90 } });
  assert.deepEqual(recorderSecondsPatch(45), { recorder: { seconds: 45 } });
});

test('every command the board calls and the event it listens to are the shell’s', async () => {
  const { invoke, calls } = fakeInvoke({ recorder_take_replay: info(), recorder_replay_track: 'bytes' });
  const shell = createReplayShell(invoke, (bytes, name) => ({ bytes, name }));
  await shell.take();
  await shell.load(info());
  await shell.discard(4);
  const commands = createRecorderCommands(invoke);
  await commands.status();
  await commands.save();
  const called = [...new Set(calls.map((call) => call[0]))].sort();
  const declared = /pub const COMMANDS: \[&str; \d+\] = \[([^\]]+)\]/.exec(readRepo('apps/lc-overlay/src/recorder/commands.rs'));
  assert.ok(declared, 'COMMANDS');
  const shellCommands = [...declared[1].matchAll(/"([a-z_]+)"/g)].map((match) => match[1]).sort();
  assert.deepEqual(called, shellCommands);
  const event = /pub const EVENT_RECORDER_REPLAY: &str = "([^"]+)";/.exec(readRepo('apps/lc-overlay/src/events.rs'));
  assert.ok(event, 'EVENT_RECORDER_REPLAY');
  assert.equal(REPLAY_EVENT, event[1]);
  const failed = /pub const EVENT_RECORDER_SAVE_FAILED: &str = "([^"]+)";/.exec(readRepo('apps/lc-overlay/src/events.rs'));
  assert.ok(failed, 'EVENT_RECORDER_SAVE_FAILED');
  assert.equal(SAVE_FAILED_EVENT, failed[1]);
});

test('the board shows the section and opens the replays it is told of', () => {
  // Wiring only: what each view does is tested above, through core/recorder.js.
  assert.match(read('web/app/views/settings.js'), /renderRecorder\(settings\)/);
  assert.match(read('web/app/main.js'), /startRecorderReplays\(\);/);
  const replay = read('web/app/views/recorder-replay.js');
  assert.match(replay, /createReplayShell\(invoke\)/);
  assert.match(replay, /listen\(REPLAY_EVENT,/);
  assert.match(replay, /listen\(SAVE_FAILED_EVENT, \(payload\) => notify\(saveFailedMessage\(payload\), true\)\)/);
  assert.match(replay, /openMontageFromFiles\(files, options\)/);
  assert.match(read('web/app/views/recorder-settings.js'), /createRecorderCommands\(invoke\)/);
});
