// Soundboard engine settings: what the « Soundboard » settings section shows
// for the `soundboard` part of `settings_get`, and the patches it sends to
// `settings_set`. Pure: no DOM, no IPC, so the tests drive it directly.
//
// The settings come from `SoundboardSettings` (apps/lc-overlay/src/config.rs,
// camelCase); the shell bounds and checks every field again, the push-to-talk
// key included (it knows which keys it can press).

export const ENGINE_SECTION_TITLE = 'Soundboard';

export const VOLUME_MAX = 200;
export const RELEASE_MAX_MS = 2000;

export const DEFAULT_ENGINE = Object.freeze({
  outputId: null,
  monitor: true,
  micVolume: 100,
  monitorVolume: 100,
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
    micVolume: wholeNumber(settings.micVolume, VOLUME_MAX, DEFAULT_ENGINE.micVolume),
    monitorVolume: wholeNumber(settings.monitorVolume, VOLUME_MAX, DEFAULT_ENGINE.monitorVolume),
    mode: MODE_OPTIONS.some((option) => option.value === settings.mode) ? settings.mode : DEFAULT_ENGINE.mode,
    muteVoice: settings.muteVoice === true,
    pushToTalk: settings.pushToTalk === true,
    pushToTalkKey: text(settings.pushToTalkKey),
    pushToTalkReleaseMs: wholeNumber(settings.pushToTalkReleaseMs, RELEASE_MAX_MS, DEFAULT_ENGINE.pushToTalkReleaseMs),
  };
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
