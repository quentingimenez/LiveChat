// « Soundboard » settings section (core/sound-engine.js). Protects what the
// section reads of the shell's `soundboard` settings (every field present,
// the shell's defaults for anything missing or out of bounds), the one-field
// patches it sends, the output list (the default output first and named, a
// saved output that is unplugged kept rather than silently dropped), the
// names of the push-to-talk keys (as the user's layout prints them, a name of
// its own for every key the shell presses), the key capture (Escape cancels, an event
// without a code is ignored), the push-to-talk limits it must state, and its
// wiring: one import and one call in settings.js, the shell commands it uses
// registered and open to the board only.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  DEFAULT_ENGINE,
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
} from '../../web/app/core/sound-engine.js';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');

const HEADPHONES = '{0.0.0.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
const SPEAKERS = '{0.0.0.00000000}.{BBBBBBBB-1111-2222-3333-444444444444}';

test('nothing sent yet: the shell’s defaults', () => {
  for (const raw of [undefined, null, 'soundboard', 42, {}]) {
    assert.deepEqual(engineSettings(raw), { ...DEFAULT_ENGINE });
  }
  // The same defaults as SoundboardSettings::default (config.rs).
  assert.deepEqual(
    { ...DEFAULT_ENGINE },
    {
      outputId: null,
      monitor: true,
      micVolume: 100,
      monitorVolume: 100,
      mode: 'cut',
      muteVoice: false,
      pushToTalk: false,
      pushToTalkKey: null,
      pushToTalkReleaseMs: 300,
    },
  );
});

test('the settings sent are kept as they are when valid', () => {
  const sent = {
    outputId: HEADPHONES,
    monitor: false,
    micVolume: 0,
    monitorVolume: VOLUME_MAX,
    mode: 'overlap',
    muteVoice: true,
    pushToTalk: true,
    pushToTalkKey: 'KeyV',
    pushToTalkReleaseMs: RELEASE_MAX_MS,
  };
  assert.deepEqual(engineSettings(sent), sent);
});

test('a field missing or out of bounds falls back to its default alone', () => {
  const settings = engineSettings({
    outputId: '   ',
    monitor: 'yes',
    micVolume: VOLUME_MAX + 1,
    monitorVolume: 50.5,
    mode: 'shuffle',
    muteVoice: 1,
    pushToTalk: 'true',
    pushToTalkKey: '',
    pushToTalkReleaseMs: -1,
  });
  assert.deepEqual(settings, { ...DEFAULT_ENGINE });
  assert.equal(engineSettings({ micVolume: VOLUME_MAX }).micVolume, VOLUME_MAX);
  assert.equal(engineSettings({ pushToTalkReleaseMs: RELEASE_MAX_MS + 1 }).pushToTalkReleaseMs, 300);
});

test('a change sends its one field under `soundboard`', () => {
  assert.deepEqual(enginePatch('micVolume', 150), { soundboard: { micVolume: 150 } });
  assert.deepEqual(enginePatch('outputId', null), { soundboard: { outputId: null } });
  assert.deepEqual(enginePatch('pushToTalkKey', 'F13'), { soundboard: { pushToTalkKey: 'F13' } });
});

test('the two modes are offered, cut first', () => {
  assert.deepEqual(
    MODE_OPTIONS.map((option) => option.value),
    ['cut', 'overlap'],
  );
  assert.equal(new Set(MODE_OPTIONS.map((option) => option.label)).size, 2);
});

test('every text of the section says something', () => {
  const texts = [ENGINE_SECTION_TITLE, MUTE_VOICE_HINT, PTT_HINT, OUTPUT_HINT, PTT_LIMITS_HINT];
  for (const shown of [...texts, ...MODE_OPTIONS.map((option) => option.label)]) {
    assert.ok(shown.trim() !== '', JSON.stringify(shown));
  }
  assert.equal(new Set(texts).size, texts.length, 'two texts are the same');
});

test('the output list starts with the default output, named', () => {
  const outputs = [
    { id: SPEAKERS, name: 'Haut-parleurs', default: true },
    { id: HEADPHONES, name: 'Casque', default: false },
    { id: '', name: 'sans id' },
    null,
    { name: 'pas d’id' },
  ];
  assert.deepEqual(outputOptions(outputs, null), [
    { value: '', label: 'Sortie par défaut (Haut-parleurs)' },
    { value: SPEAKERS, label: 'Haut-parleurs' },
    { value: HEADPHONES, label: 'Casque' },
  ]);
  for (const odd of [null, 'outputs', { outputs: [] }]) {
    assert.deepEqual(outputOptions(odd, null), [{ value: '', label: 'Sortie par défaut' }]);
  }
  // No output is the default: the first entry names none.
  assert.deepEqual(outputOptions([{ id: HEADPHONES, name: 'Casque', default: false }], null)[0], {
    value: '',
    label: 'Sortie par défaut',
  });
  // An output without a name shows its id.
  assert.equal(outputOptions([{ id: HEADPHONES }], null)[1].label, HEADPHONES);
});

test('a saved output that is unplugged stays listed', () => {
  const options = outputOptions([{ id: SPEAKERS, name: 'Haut-parleurs', default: true }], HEADPHONES);
  assert.deepEqual(options.at(-1), { value: HEADPHONES, label: 'Sortie débranchée' });
  assert.equal(outputOptions([{ id: HEADPHONES, name: 'Casque' }], HEADPHONES).length, 2, 'listed once');
  const both = [
    { id: SPEAKERS, name: 'Haut-parleurs', default: true },
    { id: HEADPHONES, name: 'Casque' },
  ];
  assert.equal(outputOptions(both, HEADPHONES).length, 3, 'plugged among others, listed once');
});

test('push-to-talk keys read as the keyboard names them', () => {
  assert.equal(keyLabel('KeyV'), 'V');
  assert.equal(keyLabel('Digit0'), '0');
  assert.equal(keyLabel('Numpad4'), '4 (pavé)');
  assert.equal(keyLabel('F13'), 'F13');
  assert.equal(keyLabel('ControlRight'), 'Ctrl droit');
  assert.equal(keyLabel('AltRight'), 'Alt Gr');
  assert.equal(keyLabel('Space'), 'Espace');
  assert.equal(keyLabel('NumpadEnter'), 'Entrée (pavé)');
  assert.equal(keyLabel('Minus'), '-', 'a writing key without a layout: its US character');
  // A code it does not know, real or not, reads as it is.
  for (const code of ['Pause', 'KeyAB', 'XKeyA', 'Digit10', 'XDigit1', 'Numpad42', 'XNumpad4']) {
    assert.equal(keyLabel(code), code);
  }
  for (const none of [null, undefined, '', '  ']) {
    assert.equal(keyLabel(none), 'Aucune touche');
  }
});

test('a key reads as the user’s layout prints it', () => {
  // What `navigator.keyboard.getLayoutMap()` gives on a French AZERTY keyboard.
  const azerty = new Map([
    ['KeyQ', 'a'],
    ['KeyA', 'q'],
    ['Digit1', '&'],
    ['Semicolon', 'm'],
    ['Quote', 'ù'],
    ['Backquote', '²'],
  ]);
  assert.equal(keyLabel('KeyQ', azerty), 'A');
  assert.equal(keyLabel('KeyA', azerty), 'Q');
  assert.equal(keyLabel('Digit1', azerty), '&');
  assert.equal(keyLabel('Semicolon', azerty), 'M');
  assert.equal(keyLabel('Quote', azerty), 'Ù');
  assert.equal(keyLabel('Backquote', azerty), '²');
  // The keys the layout does not name keep their names.
  assert.equal(keyLabel('Space', azerty), 'Espace');
  assert.equal(keyLabel('Numpad4', azerty), '4 (pavé)');
  assert.equal(keyLabel('KeyZ', new Map([['KeyZ', '']])), 'Z', 'an empty character names nothing');
});

test('every key the shell presses has a name of its own', () => {
  const keys = read('../../crates/lc-win-audio/src/keys.rs');
  const table = keys.slice(0, keys.indexOf('#[cfg(test)]'));
  const codes = [...table.matchAll(/\("([A-Za-z0-9]+)", (?:key|extended)\(/g)].map((match) => match[1]);
  assert.ok(codes.length > 100, `${codes.length} codes read`);
  const labels = codes.map((code) => keyLabel(code));
  codes.forEach((code, index) => {
    assert.ok(labels[index].trim() !== '', code);
    if (!/^F[0-9]+$/.test(code)) {
      assert.notEqual(labels[index], code, `${code} reads as its code`);
    }
  });
  assert.equal(new Set(labels).size, labels.length, 'two keys read the same');
});

test('the capture keeps the key’s place, Escape cancels', () => {
  assert.equal(capturedKey({ code: 'KeyV', key: 'v' }), 'KeyV');
  assert.equal(capturedKey({ code: 'KeyV', key: 'é' }), 'KeyV', 'the layout does not matter');
  assert.equal(capturedKey({ code: 'Escape' }), null);
  assert.equal(capturedKey({ code: '' }), undefined);
  assert.equal(capturedKey({}), undefined);
  assert.equal(capturedKey(null), undefined);
});

test('the section states what simulated keys cannot reach', () => {
  assert.ok(ENGINE_SECTION_TITLE.trim() !== '');
  assert.match(PTT_LIMITS_HINT, /administrateur/, 'the admin windows are not named');
  assert.match(PTT_LIMITS_HINT, /anti-triche/, 'the anti-cheats are not named');
  const section = read('web/app/views/sound-engine-settings.js');
  assert.match(section, /hint\(PTT_LIMITS_HINT\)/, 'the limits are not shown');
  assert.match(section, /section\(ENGINE_SECTION_TITLE,/, 'the section is not titled');
});

test('settings.js only imports the section and calls it after the microphone', () => {
  const settings = read('web/app/views/settings.js');
  const imports = settings.match(/sound-engine/g) || [];
  assert.equal(imports.length, 1, 'one import');
  assert.match(settings, /import \{ renderSoundEngine \} from '\.\/sound-engine-settings\.js';/);
  assert.match(settings, /renderMicSetup\(\),\s*renderSoundEngine\(settings\),/, 'not after « Micro (soundboard) »');
});

test('the shell commands of the section and the soundboard are the board’s', () => {
  const section = read('web/app/views/sound-engine-settings.js');
  assert.match(section, /invoke\('soundboard_outputs_get'\)/, 'the outputs are not read');
  assert.match(section, /applyPatch\(enginePatch\(/, 'changes are not saved through settings_set');
  const commands = read('src/commands.rs');
  const lib = read('src/lib.rs');
  const matrixStart = commands.indexOf('const COMMAND_MATRIX');
  const boardStart = commands.indexOf('"board",', matrixStart);
  const board = commands.slice(boardStart, commands.indexOf('];', boardStart));
  const overlay = commands.slice(matrixStart, boardStart);
  for (const command of [
    'soundboard_play',
    'soundboard_stop',
    'soundboard_pause_toggle',
    'soundboard_replay',
    'soundboard_next',
    'soundboard_previous',
    'soundboard_random',
    'soundboard_playback_get',
    'soundboard_cache_get',
    'soundboard_outputs_get',
    'soundboard_meter_start',
    'soundboard_meter_stop',
    'soundboard_levels_get',
  ]) {
    assert.match(board, new RegExp(`"${command}",`), `${command} is missing from the board's IPC matrix`);
    assert.doesNotMatch(overlay, new RegExp(`"${command}"`), `${command} is open to the overlay window`);
    assert.match(commands, new RegExp(`pub (async )?fn ${command}\\(`), `${command} is not a command`);
    assert.match(commands, new RegExp(`"${command}"[,)]`), `${command} is not checked by name`);
    assert.match(lib, new RegExp(`commands::${command},`), `${command} is not registered`);
  }
});
