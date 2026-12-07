// Soundboard microphone set-up: what the « Micro (soundboard) » settings
// section shows for the shell's view (`mic_setup_status`), and the messages
// of its actions. Pure: no DOM, no IPC, so the tests drive it directly.
//
// The view comes from `apps/lc-overlay/src/soundboard/mic_setup.rs`
// (`MicSetupView`, camelCase). Endpoint IDs compare without case: the
// registry keeps the GUID in lower case, Windows lists it as stored.

export const MIC_SECTION_TITLE = 'Micro (soundboard)';

// Installing, repairing, removing, disabling and enabling restart the audio
// engine of Windows, after one UAC prompt.
export const MIC_RESTART_WARNING =
  'Chaque changement demande l’accord administrateur de Windows et redémarre le son du PC quelques secondes : un appel en cours peut couper.';

export const MIC_TEST_HINT =
  'Un court carillon part dans ton micro : écoute-le depuis Discord ou l’enregistreur vocal de Windows.';

const UNAVAILABLE = {
  missing_helper: 'Le composant micro n’est pas fourni avec cette version de LiveChat.',
  windows_only: 'Disponible uniquement sous Windows.',
};

export function sameEndpoint(a, b) {
  return typeof a === 'string' && typeof b === 'string' && a.toLowerCase() === b.toLowerCase();
}

function deviceList(view) {
  const devices = Array.isArray(view.devices) ? view.devices : [];
  return devices
    .filter((device) => device && typeof device.id === 'string' && device.id)
    .map((device) => ({
      id: device.id,
      label: `${device.name || device.id}${device.default ? ' (par défaut)' : ''}`,
      default: Boolean(device.default),
    }));
}

// The microphone the actions apply to: the user's pick if it is still
// plugged in, else the one the APO is on, else the default one, else the
// first one.
function pickDevice(devices, selectedId, endpoint) {
  const find = (id) => devices.find((device) => sameEndpoint(device.id, id));
  return (
    find(selectedId) ||
    find(endpoint) ||
    devices.find((device) => device.default) ||
    devices[0] ||
    null
  );
}

// `view`: the shell's view, or null while it loads. `selectedId`: the
// microphone picked in the list, if any.
export function micSetupModel(view, selectedId = null) {
  if (!view || typeof view !== 'object') {
    return { loading: true, available: false, status: 'Lecture de l’état du micro…', devices: [], selectedId: null, actions: [], canTest: false };
  }
  const devices = deviceList(view);
  const selected = pickDevice(devices, selectedId, view.endpoint);
  const base = { loading: false, available: Boolean(view.available), devices, selectedId: selected ? selected.id : null, canTest: false };
  if (!view.available) {
    const status = UNAVAILABLE[view.unavailableReason] || 'L’état du micro est illisible pour le moment.';
    const actions = UNAVAILABLE[view.unavailableReason] ? [] : [{ action: 'refresh', label: 'Réessayer', primary: true }];
    return { ...base, status, actions };
  }
  if (!view.installed) {
    const actions = [];
    if (selected) {
      actions.push({ action: 'install', label: 'Installer sur ce micro', primary: true, endpoint: selected.id });
    }
    if (view.orphan) {
      actions.push({ action: 'uninstall', label: 'Retirer', danger: true });
    }
    const status = view.orphan
      ? 'Un reste d’installation est présent : retire-le ou installe de nouveau.'
      : selected
        ? 'Non installé : la soundboard ne joue pas encore dans ton micro.'
        : 'Aucun micro détecté.';
    return { ...base, status, actions };
  }
  const where = view.endpointName ? `Installé sur « ${view.endpointName} ».` : 'Installé sur un micro débranché.';
  const onSelected = selected && sameEndpoint(selected.id, view.endpoint);
  const actions = [];
  let status = where;
  if (view.needsRepair) {
    status = `${where} Une réparation est nécessaire.`;
    actions.push({ action: 'repair', label: 'Réparer', primary: true });
  }
  if (selected && !onSelected) {
    actions.push({ action: 'install', label: 'Déplacer sur ce micro', primary: !view.needsRepair && !view.endpointName, endpoint: selected.id });
  }
  if (view.disabled) {
    status = `${status} Désactivé : ton micro passe sans la soundboard.`;
    actions.push({ action: 'enable', label: 'Réactiver', primary: !view.needsRepair });
  } else {
    actions.push({ action: 'disable', label: 'Désactiver' });
  }
  actions.push({ action: 'uninstall', label: 'Retirer', danger: true });
  return { ...base, status, actions, canTest: !view.disabled && !view.needsRepair };
}

const DONE = {
  install: 'Soundboard installée sur le micro.',
  repair: 'Composant micro réparé.',
  uninstall: 'Composant micro retiré : le micro est revenu à son état d’origine.',
  disable: 'Soundboard désactivée : le micro passe sans elle.',
  enable: 'Soundboard réactivée sur le micro.',
};

const RUN_FAILURES = {
  cancelled: 'Autorisation refusée : rien n’a changé.',
  busy: 'Une opération sur le micro est déjà en cours.',
  unavailable: 'Le composant micro est introuvable.',
  bad_endpoint: 'Ce micro n’est plus branché.',
  no_user: 'Impossible d’identifier ton compte Windows.',
  not_installed: 'Le composant micro n’est pas installé.',
  missing_dll: 'Un fichier du composant micro manque : réinstalle LiveChat.',
  services: 'Le son de Windows n’a pas redémarré : redémarre le PC.',
};

// Toast text after `mic_setup_run`, and whether it reports an error.
export function runMessage(action, response) {
  if (response && response.ok) {
    return { text: DONE[action] || 'C’est fait.', error: false };
  }
  const reason = response && response.reason;
  const text = RUN_FAILURES[reason] || `L’opération sur le micro a échoué${reason ? ` (${reason})` : ''}.`;
  return { text, error: true };
}

const TEST_FAILURES = {
  busy: 'Un son de test est déjà en cours.',
  mic_idle: 'Aucune application n’utilise le micro : ouvre Discord ou l’enregistreur vocal, puis réessaie.',
  access_denied: 'Le composant est réglé pour un autre compte Windows : installe-le de nouveau depuis ce compte.',
  incompatible: 'Le composant micro n’est pas à jour : utilise « Réparer ».',
};

// Toast text after `mic_test_sound`.
export function testMessage(response) {
  if (response && response.ok) {
    return { text: 'Son de test envoyé dans le micro.', error: false };
  }
  const reason = response && response.reason;
  return { text: TEST_FAILURES[reason] || 'Impossible de jouer le son de test.', error: true };
}
