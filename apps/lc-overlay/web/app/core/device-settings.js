// Dernier `SettingsView` reçu par la board, partagé entre la page Paramètres
// et la barre « à l'antenne » sans créer de cycle d'imports entre les vues.
//
// Les pas de seek sont propres à chaque appareil (ils vivent dans le
// `config.json` local) : la barre les relit à chaque rendu, avec les valeurs
// par défaut si les réglages ne sont pas encore arrivés.

const DEFAULT_SEEK_BACK_SEC = 5;
const DEFAULT_SEEK_FORWARD_SEC = 10;
const MIN_SEEK_STEP_SEC = 1;
const MAX_SEEK_STEP_SEC = 300;

let current = null;

export function setDeviceSettings(view) {
  current = view && typeof view === 'object' ? view : null;
  if (typeof document !== 'undefined' && document && typeof document.dispatchEvent === 'function') {
    document.dispatchEvent(new CustomEvent('livechat:device-settings-updated'));
  }
}

export function currentDeviceSettings() {
  return current;
}

function seekStep(value, fallback) {
  const number = Number(value);
  if (!Number.isInteger(number) || number < MIN_SEEK_STEP_SEC || number > MAX_SEEK_STEP_SEC) {
    return fallback;
  }
  return number;
}

// Secondes des boutons −X / +Y de la barre à l'antenne.
export function seekStepSeconds() {
  const settings = current || {};
  return {
    backSec: seekStep(settings.seekBackSec, DEFAULT_SEEK_BACK_SEC),
    forwardSec: seekStep(settings.seekForwardSec, DEFAULT_SEEK_FORWARD_SEC),
  };
}
