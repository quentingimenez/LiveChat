// Soundboard engine settings: what the « Soundboard » settings section shows
// for the `soundboard` part of `settings_get`, and the patches it sends to
// `settings_set`. Pure: no DOM, no IPC, so the tests drive it directly.
//
// The settings come from `SoundboardSettings` (apps/lc-overlay/src/config.rs,
// camelCase); the shell bounds and checks every field again, the push-to-talk
// key included (it knows which keys it can press).

export const ENGINE_SECTION_TITLE = 'Soundboard';

export const RELEASE_MAX_MS = 2000;

// The dB bounds of the shell (config.rs). The gains can also be muted
// (`null`); the offset to the voice cannot.
export const MIC_GAIN_RANGE = Object.freeze({ min: -40, max: 12 });
export const MONITOR_GAIN_RANGE = Object.freeze({ min: -40, max: 6 });
export const OFFSET_RANGE = Object.freeze({ min: -20, max: 12 });

export const DEFAULT_ENGINE = Object.freeze({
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
});

export const MODE_OPTIONS = Object.freeze([
  Object.freeze({ value: 'cut', label: 'Un son coupe le précédent' }),
  Object.freeze({ value: 'overlap', label: 'Les sons se superposent' }),
]);

export const MUTE_VOICE_HINT = 'Ta voix est coupée dans le micro tant qu’un son joue, puis revient.';

export const PTT_HINT =
  'Pour Discord ou un jeu en push-to-talk : LiveChat appuie sur ta touche tant qu’un son joue, puis la relâche après le délai.';

// What simulated keys cannot reach, said once next to the switch.
export const PTT_LIMITS_HINT =
  'Limites : une fenêtre lancée en administrateur ignore les touches simulées par LiveChat, et certains anti-triches aussi.';

export const OUTPUT_HINT = 'Tu entends les sons sur cette sortie, en plus de ceux qui partent dans le micro.';

function wholeNumber(value, max, fallback) {
  return Number.isInteger(value) && value >= 0 && value <= max ? value : fallback;
}

// Whole dB inside `range`, else the fallback.
function decibels(value, range, fallback) {
  return Number.isInteger(value) && value >= range.min && value <= range.max ? value : fallback;
}

// A gain: whole dB inside `range`, or `null` for mute.
function gain(value, range, fallback) {
  return value === null ? null : decibels(value, range, fallback);
}

function text(value) {
  return typeof value === 'string' && value.trim() !== '' ? value : null;
}

// The section's settings, every field present: what the shell sent, its
// defaults for anything missing or odd.
export function engineSettings(raw) {
  const settings = raw ?? {};
  return {
    outputId: text(settings.outputId),
    monitor: typeof settings.monitor === 'boolean' ? settings.monitor : DEFAULT_ENGINE.monitor,
    // Anything but « fixed » follows the voice, the default.
    micMode: settings.micMode === 'fixed' ? 'fixed' : DEFAULT_ENGINE.micMode,
    micOffsetDb: decibels(settings.micOffsetDb, OFFSET_RANGE, DEFAULT_ENGINE.micOffsetDb),
    micGainDb: gain(settings.micGainDb, MIC_GAIN_RANGE, DEFAULT_ENGINE.micGainDb),
    monitorGainDb: gain(settings.monitorGainDb, MONITOR_GAIN_RANGE, DEFAULT_ENGINE.monitorGainDb),
    voiceLufs: Number.isFinite(settings.voiceLufs) ? settings.voiceLufs : null,
    mode: MODE_OPTIONS.some((option) => option.value === settings.mode) ? settings.mode : DEFAULT_ENGINE.mode,
    muteVoice: settings.muteVoice === true,
    pushToTalk: settings.pushToTalk === true,
    pushToTalkKey: text(settings.pushToTalkKey),
    pushToTalkReleaseMs: wholeNumber(settings.pushToTalkReleaseMs, RELEASE_MAX_MS, DEFAULT_ENGINE.pushToTalkReleaseMs),
  };
}

// Position of a gain slider: 0 is mute, 1 the range's lowest dB, then one
// position per dB up to its highest.
export function gainToSlider(db, range) {
  if (db === null || db === undefined) {
    return 0;
  }
  return Math.min(range.max, Math.max(range.min, Math.round(db))) - range.min + 1;
}

// The gain of a slider position: `null` (mute) at 0, else whole dB.
export function sliderToGain(position, range) {
  if (!(position >= 1)) {
    return null;
  }
  return Math.min(range.max, range.min + Math.round(position) - 1);
}

// A whole number with its sign, the real minus sign for a negative one.
function signed(value) {
  const whole = Math.round(value);
  if (whole > 0) {
    return `+${whole}`;
  }
  return whole < 0 ? `−${-whole}` : '0';
}

// « muet », « 0 dB », « +6 dB », « −12 dB ».
export function dbLabel(db) {
  return db === null || db === undefined ? 'muet' : `${signed(db)} dB`;
}

// A loudness: the sign of a negative one only (« −24 LUFS »).
function lufsLabel(lufs) {
  const whole = Math.round(lufs);
  return `${whole < 0 ? `−${-whole}` : whole} LUFS`;
}

export const VOICE_UNKNOWN = 'Ta voix n’a pas encore été entendue : parle, cette page écoute ton micro';

// The same while the page does not hear the microphone (the meter could not
// start, the voice is not measured, the shell ended the meter).
export const VOICE_UNKNOWN_IDLE = 'Ta voix n’a pas encore été entendue.';

// Under the « Jouer » list: the test sound is a preview.
export const PREVIEW_NOTE = 'Le son de test ne part que dans ton casque ; la barre montre son niveau dans le micro.';

export const APO_MISSING_STATUS =
  'Micro LiveChat non installé : « Suivre ma voix » en a besoin, installe-le dans la section « Micro (soundboard) ».';

// Following the voice without the microphone: no voice is learned.
export const APO_MISSING_VOICE_STATUS = `${APO_MISSING_STATUS} Les sons restent à 0 dB tant qu’il n’est pas installé.`;

export const APO_DISABLED_STATUS =
  'Micro LiveChat désactivé : « Suivre ma voix » en a besoin, réactive-le dans la section « Micro (soundboard) ».';

// The line under the microphone slider. `apoInstalled`: the LiveChat
// microphone is there (`null` while its state is read: no warning);
// `apoDisabled`: it is there but off. `micGainDb`: the gain applied now
// (`undefined` while it is read). `listening`: the page's meter hears the
// microphone, so an unknown voice can be asked to speak. A fixed gain needs
// no voice line.
export function voiceStatus({ micMode, voiceLufs, micGainDb, apoInstalled, apoDisabled = false, listening = true }) {
  if (apoInstalled === false) {
    return micMode === 'fixed' ? APO_MISSING_STATUS : APO_MISSING_VOICE_STATUS;
  }
  if (apoInstalled && apoDisabled) {
    return APO_DISABLED_STATUS;
  }
  if (micMode === 'fixed') {
    return '';
  }
  if (!Number.isFinite(voiceLufs)) {
    return listening ? VOICE_UNKNOWN : VOICE_UNKNOWN_IDLE;
  }
  const voice = `Ta voix : ${lufsLabel(voiceLufs)} (apprise en parlant)`;
  return micGainDb === undefined ? voice : `${voice} → gain appliqué ${dbLabel(micGainDb)}`;
}

const METER_VOICE_NOTES = {
  apo_missing:
    'Micro LiveChat non installé : seul le niveau de la soundboard est mesuré. Installe-le dans la section « Micro (soundboard) ».',
  apo_disabled:
    'Micro LiveChat désactivé : ta voix n’est pas mesurée. Réactive-le dans la section « Micro (soundboard) ».',
  mic_failed: 'Ton micro n’a pas pu s’ouvrir : seul le niveau de la soundboard est mesuré.',
};

// Under the meter when `soundboard_meter_start` failed: nothing is measured.
// The window's focus or its showing again tries it again.
export const METER_START_FAILED = 'Le vu-mètre n’a pas pu démarrer.';

// Under the meter, why the voice is not measured (`soundboard_meter_start`'s
// `voice`); nothing when it is.
export function meterVoiceNote(voice) {
  if (voice === 'ok') {
    return '';
  }
  return METER_VOICE_NOTES[voice] || METER_VOICE_NOTES.mic_failed;
}

// The `settings_set` patch of one field.
export function enginePatch(field, value) {
  return { soundboard: { [field]: value } };
}

// Options of the output list (`soundboard_outputs_get`): the default output
// first (its name when Windows gives it), then the others; an output saved but
// not plugged in stays listed so the choice is not lost silently.
export function outputOptions(outputs, selectedId) {
  const list = Array.isArray(outputs)
    ? outputs.filter((output) => output && typeof output.id === 'string' && output.id !== '')
    : [];
  const fallback = list.find((output) => output.default === true);
  const options = [
    {
      value: '',
      label: fallback && text(fallback.name) ? `Sortie par défaut (${fallback.name})` : 'Sortie par défaut',
    },
    ...list.map((output) => ({ value: output.id, label: text(output.name) || output.id })),
  ];
  if (selectedId && !list.some((output) => output.id === selectedId)) {
    options.push({ value: selectedId, label: 'Sortie débranchée' });
  }
  return options;
}

// Keys the layout does not name (`getLayoutMap` covers the writing keys only),
// and the writing keys' characters on a US keyboard, for want of a layout.
const KEY_NAMES = {
  Escape: 'Échap',
  Space: 'Espace',
  Enter: 'Entrée',
  NumpadEnter: 'Entrée (pavé)',
  Tab: 'Tabulation',
  Backspace: 'Retour arrière',
  CapsLock: 'Verr. maj.',
  ShiftLeft: 'Maj gauche',
  ShiftRight: 'Maj droite',
  ControlLeft: 'Ctrl gauche',
  ControlRight: 'Ctrl droit',
  AltLeft: 'Alt',
  AltRight: 'Alt Gr',
  MetaLeft: 'Windows gauche',
  MetaRight: 'Windows droite',
  ContextMenu: 'Menu',
  ArrowUp: 'Flèche haut',
  ArrowDown: 'Flèche bas',
  ArrowLeft: 'Flèche gauche',
  ArrowRight: 'Flèche droite',
  Insert: 'Inser',
  Delete: 'Suppr',
  Home: 'Début',
  End: 'Fin',
  PageUp: 'Page préc.',
  PageDown: 'Page suiv.',
  ScrollLock: 'Arrêt défil.',
  NumpadMultiply: '* (pavé)',
  NumpadSubtract: '- (pavé)',
  NumpadAdd: '+ (pavé)',
  NumpadDecimal: '. (pavé)',
  NumpadDivide: '/ (pavé)',
  Backquote: '`',
  Minus: '-',
  Equal: '=',
  BracketLeft: '[',
  BracketRight: ']',
  Backslash: '\\',
  Semicolon: ';',
  Quote: "'",
  Comma: ',',
  Period: '.',
  Slash: '/',
  IntlBackslash: '<',
};

// A readable name for a `KeyboardEvent.code` (the key's place, as the shell
// presses it): the character the user's layout puts there when `layout` (the
// map of `navigator.keyboard.getLayoutMap()`) knows it, so `KeyQ` reads `A`
// on an AZERTY keyboard; else `KeyQ` → `Q`, `Numpad4` → `4 (pavé)`, `F13` →
// `F13`, and a code it does not know as it is.
export function keyLabel(code, layout = null) {
  const key = text(code);
  if (!key) {
    return 'Aucune touche';
  }
  const typed = layout ? text(layout.get(key)) : null;
  if (typed) {
    return typed.toUpperCase();
  }
  if (KEY_NAMES[key]) {
    return KEY_NAMES[key];
  }
  const letter = /^Key([A-Z])$/.exec(key);
  if (letter) {
    return letter[1];
  }
  const digit = /^Digit([0-9])$/.exec(key);
  if (digit) {
    return digit[1];
  }
  const numpad = /^Numpad([0-9])$/.exec(key);
  if (numpad) {
    return `${numpad[1]} (pavé)`;
  }
  return key;
}

// The key a capture keeps from a `keydown`: its `code`; `null` for Escape,
// which cancels the capture; `undefined` for an event without a code.
export function capturedKey(event) {
  const code = event && text(event.code);
  if (!code) {
    return undefined;
  }
  return code === 'Escape' ? null : code;
}
