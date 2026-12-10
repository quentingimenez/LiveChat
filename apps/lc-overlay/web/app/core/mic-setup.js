// Soundboard microphone set-up: what the « Micro (soundboard) » settings
// section shows for the shell's view (`mic_setup_status`), the banner of the
// Soundboard tab, and the messages of the actions. Pure: no DOM, no IPC, so
// the tests drive it directly.
//
// The view comes from `apps/lc-overlay/src/soundboard/mic_setup.rs`
// (`MicSetupView`, camelCase): one entry per microphone, plugged in or not,
// saying whether it carries the component (`equipped`), lost it to Windows
// (`lost`), is unplugged or disabled in Windows, and how many microphones
// can carry it at once (`maxMicrophones`). Endpoint IDs compare without
// case: the registry keeps the GUID in lower case, Windows lists it as
// stored.

export const MIC_SECTION_TITLE = 'Micro (soundboard)';

// Applying, repairing, removing, disabling and enabling restart the audio
// engine of Windows, after one UAC prompt.
export const MIC_RESTART_WARNING =
  'Chaque changement demande l’accord administrateur de Windows et redémarre le son du PC deux secondes environ : un appel en cours peut couper.';

export const MIC_TEST_HINT =
  'Un court carillon part dans chaque micro équipé qu’une application utilise : écoute-le depuis Discord ou l’enregistreur vocal de Windows.';

const UNAVAILABLE = {
  missing_helper: 'Le composant micro n’est pas fourni avec cette version de LiveChat.',
  windows_only: 'Disponible uniquement sous Windows.',
};

export function sameEndpoint(a, b) {
  return typeof a === 'string' && typeof b === 'string' && a.toLowerCase() === b.toLowerCase();
}

// Why a microphone does not record: null when it does.
function offline(device) {
  if (device.disabled) {
    return 'désactivé dans Windows';
  }
  return device.unplugged ? 'débranché' : null;
}

function deviceList(view) {
  const devices = Array.isArray(view.devices) ? view.devices : [];
  return devices
    .filter((device) => device && typeof device.id === 'string' && device.id)
    .map((device) => {
      const listed = {
        id: device.id,
        label: `${device.name || device.id}${device.default ? ' (par défaut)' : ''}`,
        name: device.name || device.id,
        default: Boolean(device.default),
        equipped: Boolean(device.equipped),
        lost: Boolean(device.lost),
        unplugged: Boolean(device.unplugged),
        disabled: Boolean(device.disabled),
      };
      return { ...listed, state: offline(listed) };
    });
}

// Why none of the equipped microphones records, for the status and the
// banner.
function silentWhy(equipped) {
  if (equipped.every((device) => device.disabled)) {
    return 'désactivés dans Windows';
  }
  if (equipped.every((device) => !device.disabled)) {
    return 'débranchés';
  }
  return 'débranchés ou désactivés dans Windows';
}

// The equipped microphones, none of which records.
function silentText(equipped) {
  if (equipped.length === 1) {
    return `Équipé : ${names(equipped)}, ${equipped[0].state}.`;
  }
  return `Les micros équipés sont ${silentWhy(equipped)}.`;
}

// How many microphones can carry the component at once; no limit when the
// view does not say.
function limitOf(view) {
  return Number.isInteger(view.maxMicrophones) && view.maxMicrophones > 0 ? view.maxMicrophones : Infinity;
}

// The microphones the component is meant to be on: the ones that carry it
// and the ones Windows took it from.
function wanted(devices) {
  return devices.filter((device) => device.equipped || device.lost).map((device) => device.id);
}

function sameSet(a, b) {
  return a.length === b.length && a.every((id) => b.some((other) => sameEndpoint(id, other)));
}

function names(devices) {
  return devices.map((device) => `« ${device.name} »`).join(', ');
}

// `view`: the shell's view, or null while it loads. `picks`: the IDs ticked
// in the list, or null while the list follows the view. Returns the
// status, the list with its ticks, « Appliquer » (`apply`: enabled when the
// ticks differ from what is on the PC, with the run it starts) and the
// other actions.
export function micSetupModel(view, picks = null) {
  if (!view || typeof view !== 'object') {
    return { loading: true, available: false, status: 'Lecture de l’état du micro…', devices: [], apply: null, actions: [], canTest: false };
  }
  const listed = deviceList(view);
  const current = wanted(listed);
  // A tick on a microphone gone from the list is dropped.
  const ticked = Array.isArray(picks)
    ? listed.filter((device) => picks.some((id) => sameEndpoint(id, device.id))).map((device) => device.id)
    : current;
  // As many ticks as the helper accepts: the other boxes wait.
  const limit = limitOf(view);
  const full = ticked.length >= limit;
  const devices = listed.map((device) => {
    const checked = ticked.includes(device.id);
    return { ...device, checked, blocked: full && !checked };
  });
  const base = {
    loading: false,
    available: Boolean(view.available),
    devices,
    apply: null,
    canTest: false,
    limit: full ? `${limit} micros au plus.` : null,
  };
  if (!view.available) {
    const status = UNAVAILABLE[view.unavailableReason] || 'L’état du micro est illisible pour le moment.';
    const actions = UNAVAILABLE[view.unavailableReason] ? [] : [{ action: 'refresh', label: 'Réessayer', primary: true }];
    return { ...base, status, actions };
  }
  // A leftover (no record) has something to apply even with the ticks on
  // the microphones that carry the component: the record.
  const changed = (!sameSet(ticked, current) || (Boolean(view.orphan) && ticked.length > 0)) && ticked.length <= limit;
  const apply =
    devices.length > 0
      ? {
          label: 'Appliquer',
          enabled: changed,
          primary: changed,
          // Nothing ticked: the component leaves every microphone, as with
          // « Tout retirer ».
          run: ticked.length > 0 ? { action: 'install', endpoints: ticked } : { action: 'uninstall' },
        }
      : null;
  const equipped = devices.filter((device) => device.equipped);
  const lost = devices.filter((device) => device.lost);
  const actions = [];
  if (!view.installed) {
    if (view.orphan) {
      actions.push({ action: 'uninstall', label: 'Tout retirer', danger: true });
    }
    let status = 'Aucun micro détecté.';
    if (view.orphan) {
      status = 'Un reste d’installation est présent : retire-le, ou coche tes micros et applique.';
    } else if (devices.length > 0) {
      status = 'Aucun micro équipé : la soundboard ne joue pas encore dans ton micro.';
    }
    return { ...base, apply, status, actions };
  }
  const parts = [];
  if (equipped.length === 0) {
    // A microphone Windows took the component from says it below.
    if (lost.length === 0) {
      parts.push('Aucun micro équipé.');
    }
  } else if (equipped.every((device) => device.state)) {
    parts.push(silentText(equipped));
  } else {
    parts.push(`Équipé : ${names(equipped)}.`);
  }
  if (lost.length > 0) {
    parts.push(`Windows a retiré le composant de ${names(lost)}.`);
  }
  if (view.needsRepair) {
    // The lost microphones already say why.
    if (lost.length === 0) {
      parts.push('Une réparation est nécessaire.');
    }
    actions.push({ action: 'repair', label: 'Réparer', primary: true });
  }
  if (view.disabled) {
    parts.push('Désactivé : tes micros passent sans la soundboard.');
    actions.push({ action: 'enable', label: 'Réactiver', primary: !view.needsRepair });
  } else {
    actions.push({ action: 'disable', label: 'Désactiver' });
  }
  actions.push({ action: 'uninstall', label: 'Tout retirer', danger: true });
  const recording = equipped.some((device) => !device.state);
  return { ...base, apply, status: parts.join(' '), actions, canTest: recording && !view.disabled && !view.needsRepair };
}

// The banner of the Soundboard tab when the sounds do not reach any
// microphone, with « Régler » leading to the settings section; null when
// they do, while the state loads, or when nothing can be set here (another
// system, a build without the component, an unreadable state).
export function micBanner(view) {
  if (!view || typeof view !== 'object' || !view.available) {
    return null;
  }
  const devices = deviceList(view);
  const equipped = devices.filter((device) => device.equipped);
  let text = null;
  if (!view.installed || equipped.length === 0) {
    text = 'Aucun micro n’a le composant : tes sons ne partent pas dans ton micro.';
  } else if (view.needsRepair) {
    text = 'Le composant micro doit être réparé : tes sons ne partent peut-être pas dans ton micro.';
  } else if (view.disabled) {
    text = 'Composant micro désactivé : tes sons ne partent pas dans ton micro.';
  } else if (equipped.every((device) => device.state)) {
    const silent =
      equipped.length === 1
        ? `Le micro équipé, ${names(equipped)}, est ${equipped[0].state}`
        : `Les micros équipés sont ${silentWhy(equipped)}`;
    text = `${silent} : tes sons ne partent pas dans ton micro.`;
  }
  return text ? { text, action: 'Régler' } : null;
}

const DONE = {
  install: 'Les micros cochés reçoivent la soundboard.',
  repair: 'Composant micro réparé.',
  uninstall: 'Composant micro retiré : les micros sont revenus à leur état d’origine.',
  disable: 'Soundboard désactivée : les micros passent sans elle.',
  enable: 'Soundboard réactivée sur les micros.',
};

const RUN_FAILURES = {
  cancelled: 'Autorisation refusée : rien n’a changé.',
  busy: 'Une opération sur le micro est déjà en cours.',
  unavailable: 'Le composant micro est introuvable.',
  bad_endpoint: 'Un des micros n’est plus branché.',
  too_many: 'Trop de micros cochés : décoche ceux qui ne servent pas.',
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
  access_denied: 'Le composant est réglé pour un autre compte Windows : applique de nouveau tes micros depuis ce compte.',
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
