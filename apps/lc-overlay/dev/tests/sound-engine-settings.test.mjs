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
  MIC_GAIN_RANGE,
  MONITOR_GAIN_RANGE,
  OFFSET_RANGE,
  RELEASE_MAX_MS,
  VOICE_UNKNOWN,
  VOICE_UNKNOWN_IDLE,
  capturedKey,
  dbLabel,
  enginePatch,
  engineSettings,
  gainToSlider,
  keyLabel,
  meterVoiceNote,
  outputOptions,
  sliderToGain,
  voiceStatus,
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
      micMode: 'voice',
      micOffsetDb: 0,
      micGainDb: 0,
      monitorGainDb: 0,
      voiceLufs: null,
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
    micMode: 'fixed',
    micOffsetDb: OFFSET_RANGE.min,
    micGainDb: MIC_GAIN_RANGE.max,
    monitorGainDb: MONITOR_GAIN_RANGE.min,
    voiceLufs: -23.4,
    mode: 'overlap',
    muteVoice: true,
    pushToTalk: true,
    pushToTalkKey: 'KeyV',
    pushToTalkReleaseMs: RELEASE_MAX_MS,
  };
  assert.deepEqual(engineSettings(sent), sent);
  // Muted gains are kept muted, not reset to their default.
  const muted = engineSettings({ micGainDb: null, monitorGainDb: null });
  assert.equal(muted.micGainDb, null);
  assert.equal(muted.monitorGainDb, null);
  for (const [field, range] of [
    ['micOffsetDb', OFFSET_RANGE],
    ['micGainDb', MIC_GAIN_RANGE],
    ['monitorGainDb', MONITOR_GAIN_RANGE],
  ]) {
    assert.equal(engineSettings({ [field]: range.min })[field], range.min, `${field} min`);
    assert.equal(engineSettings({ [field]: range.max })[field], range.max, `${field} max`);
  }
});

test('a field missing or out of bounds falls back to its default alone', () => {
  const settings = engineSettings({
    outputId: '   ',
    monitor: 'yes',
    micMode: 'loud',
    micOffsetDb: OFFSET_RANGE.max + 1,
    micGainDb: MIC_GAIN_RANGE.min - 1,
    monitorGainDb: 1.5,
    voiceLufs: 'loud',
    mode: 'shuffle',
    muteVoice: 1,
    pushToTalk: 'true',
    pushToTalkKey: '',
    pushToTalkReleaseMs: -1,
  });
  assert.deepEqual(settings, { ...DEFAULT_ENGINE });
  assert.equal(engineSettings({ micOffsetDb: OFFSET_RANGE.min - 1 }).micOffsetDb, 0);
  assert.equal(engineSettings({ micOffsetDb: null }).micOffsetDb, 0, 'the offset has no mute');
  assert.equal(engineSettings({ micGainDb: MIC_GAIN_RANGE.max + 1 }).micGainDb, 0);
  assert.equal(engineSettings({ monitorGainDb: MONITOR_GAIN_RANGE.max + 1 }).monitorGainDb, 0);
  assert.equal(engineSettings({ monitorGainDb: MONITOR_GAIN_RANGE.min - 1 }).monitorGainDb, 0);
  assert.equal(engineSettings({ voiceLufs: Number.NaN }).voiceLufs, null);
  assert.equal(engineSettings({ voiceLufs: Infinity }).voiceLufs, null);
  // The old percentages are gone: they are not read any more.
  assert.equal('micVolume' in engineSettings({ micVolume: 50 }), false);
  assert.equal('monitorVolume' in engineSettings({ monitorVolume: 50 }), false);
  assert.equal(engineSettings({ pushToTalkReleaseMs: RELEASE_MAX_MS + 1 }).pushToTalkReleaseMs, 300);
});

test('a change sends its one field under `soundboard`', () => {
  assert.deepEqual(enginePatch('micGainDb', -6), { soundboard: { micGainDb: -6 } });
  assert.deepEqual(enginePatch('monitorGainDb', null), { soundboard: { monitorGainDb: null } });
  assert.deepEqual(enginePatch('outputId', null), { soundboard: { outputId: null } });
  assert.deepEqual(enginePatch('pushToTalkKey', 'F13'), { soundboard: { pushToTalkKey: 'F13' } });
});

test('the dB ranges are the shell’s', () => {
  assert.deepEqual({ ...MIC_GAIN_RANGE }, { min: -40, max: 12 });
  assert.deepEqual({ ...MONITOR_GAIN_RANGE }, { min: -40, max: 6 });
  assert.deepEqual({ ...OFFSET_RANGE }, { min: -20, max: 12 });
});

test('a gain slider goes mute, then every dB of its range, and back', () => {
  for (const range of [MIC_GAIN_RANGE, MONITOR_GAIN_RANGE]) {
    assert.equal(gainToSlider(null, range), 0, 'mute is the first position');
    assert.equal(gainToSlider(undefined, range), 0, 'no gain is mute, not NaN');
    assert.equal(sliderToGain(0, range), null, 'the first position is mute');
    assert.equal(gainToSlider(range.min, range), 1, 'the lowest gain is the second position');
    assert.equal(sliderToGain(1, range), range.min);
    const last = range.max - range.min + 1;
    assert.equal(gainToSlider(range.max, range), last);
    assert.equal(sliderToGain(last, range), range.max);
    for (let db = range.min; db <= range.max; db += 1) {
      const position = gainToSlider(db, range);
      assert.equal(sliderToGain(position, range), db, `${db} dB`);
    }
    // Positions out of the slider land on its ends.
    assert.equal(sliderToGain(last + 5, range), range.max);
    assert.equal(sliderToGain(-3, range), null);
    assert.equal(gainToSlider(range.max + 9, range), last);
    assert.equal(gainToSlider(range.min - 9, range), 1, 'a gain under the range is not mute');
  }
});

test('a dB value reads with its sign and the real minus', () => {
  assert.equal(dbLabel(null), 'muet');
  assert.equal(dbLabel(undefined), 'muet');
  assert.equal(dbLabel(0), '0 dB');
  assert.equal(dbLabel(6), '+6 dB');
  assert.equal(dbLabel(-12), '\u221212 dB');
  assert.doesNotMatch(dbLabel(-12), /-/, 'a hyphen instead of the minus sign');
});

test('the voice line: unknown, learned, then the gain applied', () => {
  assert.equal(
    VOICE_UNKNOWN,
    'Ta voix n’a pas encore été entendue : parle, cette page écoute ton micro',
  );
  assert.equal(voiceStatus({ micMode: 'voice', voiceLufs: null, micGainDb: 0, apoInstalled: true }), VOICE_UNKNOWN);
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: -24, micGainDb: -6, apoInstalled: true }),
    'Ta voix : \u221224 LUFS (apprise en parlant) \u2192 gain appliqué \u22126 dB',
  );
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: -23.6, micGainDb: 3, apoInstalled: true }),
    'Ta voix : \u221224 LUFS (apprise en parlant) \u2192 gain appliqué +3 dB',
    'the loudness is rounded to the dB',
  );
  // No minus sign on a loudness that is not negative.
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: -0.2, micGainDb: undefined, apoInstalled: true }),
    'Ta voix : 0 LUFS (apprise en parlant)',
  );
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: 3, micGainDb: undefined, apoInstalled: true }),
    'Ta voix : 3 LUFS (apprise en parlant)',
  );
  // The applied gain not read yet: the voice alone.
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: -24, micGainDb: undefined, apoInstalled: true }),
    'Ta voix : \u221224 LUFS (apprise en parlant)',
  );
  // The microphone state not read yet: the voice line as if installed.
  assert.equal(voiceStatus({ micMode: 'voice', voiceLufs: null, micGainDb: 0, apoInstalled: null }), VOICE_UNKNOWN);
  // A fixed gain needs no voice line.
  assert.equal(voiceStatus({ micMode: 'fixed', voiceLufs: -24, micGainDb: -6, apoInstalled: true }), '');
});

test('the voice line says the page listens only while it does', () => {
  assert.equal(VOICE_UNKNOWN_IDLE, 'Ta voix n’a pas encore été entendue.');
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: null, micGainDb: 0, apoInstalled: true, listening: false }),
    VOICE_UNKNOWN_IDLE,
  );
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: null, micGainDb: 0, apoInstalled: true, listening: true }),
    VOICE_UNKNOWN,
  );
  // A learned voice reads the same, the page listening or not.
  assert.equal(
    voiceStatus({ micMode: 'voice', voiceLufs: -24, micGainDb: -6, apoInstalled: true, listening: false }),
    voiceStatus({ micMode: 'voice', voiceLufs: -24, micGainDb: -6, apoInstalled: true, listening: true }),
  );
});

test('without the LiveChat microphone, the line points to « Micro (soundboard) »', () => {
  for (const micMode of ['voice', 'fixed']) {
    const missing = voiceStatus({ micMode, voiceLufs: -24, micGainDb: 0, apoInstalled: false });
    assert.match(missing, /non installé/);
    assert.match(missing, /« Micro \(soundboard\) »/);
    // Following the voice without the microphone: the sounds keep 0 dB.
    if (micMode === 'voice') {
      assert.match(missing, /Les sons restent à 0 dB tant qu’il n’est pas installé\./);
    } else {
      assert.doesNotMatch(missing, /0 dB/, 'a fixed gain is not stuck at 0 dB');
    }
    const off = voiceStatus({ micMode, voiceLufs: -24, micGainDb: 0, apoInstalled: true, apoDisabled: true });
    assert.match(off, /désactivé/);
    assert.match(off, /« Micro \(soundboard\) »/);
  }
});

test('the meter says why the voice is not measured', () => {
  assert.equal(meterVoiceNote('ok'), '');
  const notes = ['apo_missing', 'apo_disabled', 'mic_failed', 'unknown', undefined].map(meterVoiceNote);
  for (const note of notes) {
    assert.ok(note.trim() !== '');
  }
  assert.match(notes[0], /non installé/);
  assert.match(notes[0], /« Micro \(soundboard\) »/);
  assert.match(notes[1], /désactivé/);
  assert.match(notes[1], /« Micro \(soundboard\) »/);
  assert.equal(new Set(notes.slice(0, 3)).size, 3, 'two reasons read the same');
  assert.equal(notes[3], notes[2], 'an unknown answer reads as a microphone that failed');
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
  // The section, and the meter's start on an entry (`openSettings`).
  assert.match(settings, /import \{ followMeterPage, renderSoundEngine \} from '\.\/sound-engine-settings\.js';/);
  assert.match(settings, /loadMicSetup\(\);\s*\/\/[^\n]*\n\s*followMeterPage\('entry'\);/, 'an entry does not start the meter');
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
    'soundboard_preview',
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
