// Global shortcuts of the device settings (« Raccourcis » section): the rows
// of `settings.shortcuts`, and the message of a saved shortcut the shell could
// not register (pure helpers, no DOM state).
//
// The rows follow `ShortcutSettings::entries` in the shell (config.rs), in the
// same order: the device actions, then the soundboard actions.

export const SHORTCUT_GROUPS = [
  {
    title: null,
    rows: [
      ['stop', 'Arrêter le média pour tous'],
      ['stopLocal', 'Arrêter le média chez moi'],
      ['muteAll', 'Couper tous les médias ici'],
      ['openBoard', 'Ouvrir la board'],
    ],
  },
  {
    title: 'Soundboard',
    rows: [
      ['soundboardStop', 'Arrêter les sons'],
      ['soundboardPause', 'Pause ou reprise'],
      ['soundboardReplay', 'Rejouer le dernier son'],
      ['soundboardRandom', 'Son aléatoire'],
      ['soundboardNext', 'Son suivant'],
      ['soundboardPrevious', 'Son précédent'],
      ['soundboardSaveReplay', 'Sauver le replay'],
    ],
  },
];

// Sources of `shortcut_conflicts_get` that are settings rows.
const SETTINGS_SOURCES = ['shortcut', 'soundboard_local'];

export const OS_REFUSED_MESSAGE = 'Inactif : Windows refuse ce raccourci, une autre application l’utilise déjà.';

// The `shortcut_conflicts_get` list, or an empty one for anything else.
export function shortcutConflicts(payload) {
  return Array.isArray(payload) ? payload.filter((item) => item && typeof item === 'object') : [];
}

// Why the settings shortcut `accelerator` is saved but not registered, or
// null when it works.
export function lostShortcutMessage(conflicts, accelerator) {
  if (!accelerator) {
    return null;
  }
  const lost = shortcutConflicts(conflicts).find(
    (item) => item.accelerator === accelerator && SETTINGS_SOURCES.includes(item.source),
  );
  if (!lost) {
    return null;
  }
  if (lost.reason === 'conflict' && lost.winner) {
    return `Inactif : ce raccourci est déjà pris par « ${lost.winner} ».`;
  }
  return OS_REFUSED_MESSAGE;
}
