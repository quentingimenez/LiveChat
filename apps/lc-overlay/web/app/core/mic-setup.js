// Soundboard microphone set-up: what the « Micro (soundboard) » settings
// section shows for the shell's view (`mic_setup_status`), the banner of the
// Soundboard tab, and the messages of the actions. Pure: no DOM, no IPC, so
// the tests drive it directly.
//
// The view comes from `apps/lc-overlay/src/soundboard/mic_setup.rs`
// (`MicSetupView`, camelCase): one entry per microphone, plugged in or not,
// saying whether it carries the component (`equipped`), was never seen
// running it (`unchecked`), never started it while nothing showed it loads
// anywhere (`silent`, then `silentAgain` after a repair), lost it to
// Windows (`lost`), is one Windows runs
// no effect on (`refused`: it cannot be ticked; `retry`: refused at its last
// try with no driver to tie that to, so ticking it tries it again), is
// unplugged or disabled in Windows, and how many microphones can carry it
// at once (`maxMicrophones`). Endpoint IDs compare without case: the
// registry keeps the GUID in lower case, Windows lists it as stored.

export const MIC_SECTION_TITLE = 'Micro (soundboard)';

// Applying, repairing, removing, disabling and enabling restart the audio
// engine of Windows, after one UAC prompt: the sound stopped 0.5 s as heard
// on the PC of 2026-12-11 (docs/rust/soundboard-mic.md), the prompt itself
// about as long.
export const MIC_RESTART_WARNING =
  'Chaque changement demande l’accord administrateur de Windows et redémarre le son du PC une demi-seconde environ : un appel en cours peut couper.';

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

// The tags after a microphone's name besides `offline`: Windows' default
// microphone, Windows took the component from it, the component was never
// seen running on it, it never started there, Windows runs no effect on it.
export const MIC_TAG_DEFAULT = 'par défaut';
export const MIC_TAG_LOST = 'à réparer';
export const MIC_TAG_UNCHECKED = 'non vérifié';
export const MIC_TAG_SILENT = 'le composant n’y a pas démarré';
export const MIC_TAG_REFUSED = 'Windows n’applique pas d’effets à ce micro';

function deviceList(view) {
  const devices = view && Array.isArray(view.devices) ? view.devices : [];
  return devices
    .filter((device) => device && typeof device.id === 'string' && device.id)
    .map((device) => {
      // Windows runs no effect on a refused microphone: never equipped.
      const refused = Boolean(device.refused);
      const equipped = Boolean(device.equipped) && !refused;
      const lost = Boolean(device.lost) && !refused;
      // Refused at its last try, it may be ticked again: once equipped, it
      // runs.
      const retry = Boolean(device.retry) && !refused && !equipped && !lost;
      const listed = {
        id: device.id,
        name: device.name || device.id,
        default: Boolean(device.default),
        equipped,
        unchecked: equipped && Boolean(device.unchecked),
        // The component never started on it: once (« Réparer » tries it
        // again), or again.
        silent: equipped && Boolean(device.silent),
        silentAgain: equipped && Boolean(device.silentAgain),
        lost,
        // The component is meant to be on it: shown above the others.
        applied: equipped || lost,
        refused,
        retry,
        // Windows ran no effect on it, for good or at its last try.
        declined: refused || retry,
        unplugged: Boolean(device.unplugged),
        disabled: Boolean(device.disabled),
      };
      const state = offline(listed);
      const tags = [
        listed.default ? MIC_TAG_DEFAULT : null,
        state,
        listed.lost ? MIC_TAG_LOST : null,
        listed.unchecked ? MIC_TAG_UNCHECKED : null,
        neverStarted(listed) ? MIC_TAG_SILENT : null,
        listed.declined ? MIC_TAG_REFUSED : null,
      ].filter(Boolean);
      return { ...listed, state, tags };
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

// The equipped microphones, none of which records: the list names them.
function silentText(equipped) {
  if (equipped.length === 1) {
    return `Le micro équipé est ${equipped[0].state}.`;
  }
  return `Les micros équipés sont ${silentWhy(equipped)}.`;
}

// The equipped microphones the component never started on, either time.
function neverStarted(device) {
  return device.silent || device.silentAgain;
}

// How many microphones can carry the component at once; no limit when the
// view does not say.
function limitOf(view) {
  return Number.isInteger(view.maxMicrophones) && view.maxMicrophones > 0 ? view.maxMicrophones : Infinity;
}

// The microphones the component is meant to be on: the ones that carry it
// and the ones Windows took it from.
function wanted(devices) {
  return devices.filter((device) => device.applied).map((device) => device.id);
}

function sameSet(a, b) {
  return a.length === b.length && a.every((id) => b.some((other) => sameEndpoint(id, other)));
}

function names(devices) {
  return devices.map((device) => `« ${device.name} »`).join(', ');
}

// How the microphones that could not be checked read, one or several.
function notChecked(devices, done) {
  const one = devices.length === 1;
  const verb = one ? 'n’a pas' : 'n’ont pas';
  const checked = one ? 'vérifié' : 'vérifiés';
  return `${names(devices)} ${verb} ${done} ${checked} : « Réparer » ${one ? 'le' : 'les'} vérifiera`;
}

// When the unplugged or disabled ones of `devices` can be checked: once
// back, as `silentWhy` names their state.
function onceBack(devices) {
  const one = devices.length === 1;
  const plural = one ? '' : 's';
  if (devices.every((device) => device.disabled)) {
    return ` une fois réactivé${plural} dans Windows`;
  }
  if (devices.every((device) => !device.disabled)) {
    return ` une fois rebranché${plural}`;
  }
  return ` une fois rebranché${plural} ou réactivé${plural} dans Windows`;
}

// `view`: the shell's view, or null while it loads. `picks`: the IDs ticked
// in the list, or null while the list follows the view. Returns the
// status (what is wrong, empty when nothing is: the list names the
// microphones), the list with its ticks (`applied` on the microphones the
// component is meant to be on, shown above the others: the state applied,
// never the ticks, so a tick moves nothing), « Appliquer » (`apply`:
// enabled when the ticks differ from what is on the PC, with the run it
// starts) and the other actions.
export function micSetupModel(view, picks = null) {
  if (!view || typeof view !== 'object') {
    return { loading: true, available: false, status: 'Lecture de l’état du micro…', devices: [], apply: null, actions: [], canTest: false };
  }
  const listed = deviceList(view);
  const current = wanted(listed);
  // A tick on a microphone gone from the list, or one Windows runs no
  // effect on, is dropped.
  const ticked = Array.isArray(picks)
    ? listed
        .filter((device) => !device.refused && picks.some((id) => sameEndpoint(id, device.id)))
        .map((device) => device.id)
    : current;
  // As many ticks as the helper accepts: the other boxes wait.
  const limit = limitOf(view);
  const full = ticked.length >= limit;
  const devices = listed.map((device) => {
    const checked = ticked.includes(device.id);
    return { ...device, checked, blocked: device.refused || (full && !checked) };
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
  }
  if (lost.length > 0) {
    parts.push(`Windows a retiré le composant de ${names(lost)}.`);
  }
  // Equipped and recording: never seen running, or silent once, « Réparer
  // » checks them; silent again, a repair would only meet the same
  // silence. The check waits for the component to be enabled.
  const recording = equipped.filter((device) => !device.state);
  const unverified = recording.filter((device) => device.unchecked);
  const silentOnce = recording.filter((device) => device.silent);
  const toCheck = recording.filter((device) => device.unchecked || device.silent);
  const silentAgain = recording.filter((device) => device.silentAgain);
  if (view.needsRepair) {
    // The lost microphones already say why.
    if (lost.length === 0) {
      parts.push('Une réparation est nécessaire.');
    }
  } else if (view.disabled) {
    if (toCheck.length > 0) {
      parts.push(`« Réparer » vérifiera ${names(toCheck)} une fois le composant réactivé.`);
    }
  } else {
    if (unverified.length > 0) {
      parts.push(`${notChecked(unverified, 'encore été')}.`);
    }
    if (silentOnce.length > 0) {
      parts.push(`Le composant n’a pas démarré sur ${names(silentOnce)} : « Réparer » essaie encore une fois.`);
    }
  }
  if (silentAgain.length > 0) {
    parts.push(`Le composant n’a toujours pas démarré sur ${names(silentAgain)} : la soundboard n’y joue pas.`);
  }
  if (view.needsRepair || (!view.disabled && toCheck.length > 0)) {
    actions.push({ action: 'repair', label: 'Réparer', primary: true });
  }
  if (view.disabled) {
    parts.push('Désactivé : tes micros passent sans la soundboard.');
    actions.push({ action: 'enable', label: 'Réactiver', primary: !view.needsRepair });
  } else {
    actions.push({ action: 'disable', label: 'Désactiver' });
  }
  actions.push({ action: 'uninstall', label: 'Tout retirer', danger: true });
  // The chime goes where the component runs.
  const heard = recording.some((device) => !neverStarted(device));
  return { ...base, apply, status: parts.join(' '), actions, canTest: heard && !view.disabled && !view.needsRepair };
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
  } else if (equipped.every((device) => device.state || neverStarted(device))) {
    const silent = equipped.filter((device) => !device.state);
    text = `Le composant n’a pas démarré sur ${names(silent)} : tes sons ne partent pas dans ton micro.`;
  }
  return text ? { text, action: 'Régler' } : null;
}

// What a run is doing, beside the button clicked while it goes: the UAC prompt
// (`consent`, from the shell), the change with the audio restart
// (`applying`), the check of the microphones just equipped (`checking`),
// both from the elevated helper.
const PROGRESS_CHANGE = {
  install: 'Installation et redémarrage du son…',
  repair: 'Installation et redémarrage du son…',
  uninstall: 'Retrait et redémarrage du son…',
};

export function progressText(action, phase) {
  if (phase === 'checking') {
    return 'Vérification des micros…';
  }
  if (phase === 'applying') {
    return PROGRESS_CHANGE[action] || 'Redémarrage du son…';
  }
  return 'En attente de l’accord de Windows…';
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
  not_loaded: 'Le composant n’a démarré sur aucun micro.',
};

// The microphones of `after` that are `flag` and were not in `before`, or
// were ticked in the run (`endpoints`): tried again, still so.
function newly(flag, before, after, endpoints) {
  const was = deviceList(before);
  const tried = (device) => endpoints.some((id) => sameEndpoint(id, device.id));
  return deviceList(after).filter(
    (device) => device[flag] && (tried(device) || !was.some((old) => old[flag] && sameEndpoint(old.id, device.id))),
  );
}

// What a successful installation or repair found while checking the
// microphones: the ones Windows runs no effect on (put back as they were),
// the ones it could not check, which « Réparer » checks once they record.
// Null when there is nothing to add.
function checkNotes(before, after, endpoints) {
  const refused = newly('declined', before, after, endpoints);
  const unchecked = newly('unchecked', before, after, endpoints);
  const notes = [];
  if (refused.length > 0) {
    const kept = refused.length === 1 ? 'il est resté comme avant' : 'ils sont restés comme avant';
    notes.push(`Windows n’applique pas d’effets à ${names(refused)} : ${kept}.`);
  }
  const recording = unchecked.filter((device) => !device.state);
  const away = unchecked.filter((device) => device.state);
  if (recording.length > 0) {
    notes.push(`${notChecked(recording, 'pu être')}.`);
  }
  if (away.length > 0) {
    notes.push(`${notChecked(away, 'pu être')}${onceBack(away)}.`);
  }
  if (notes.length === 0) {
    return null;
  }
  return { notes, equipped: deviceList(after).some((device) => device.equipped) };
}

// Switching the component off or on: the line above the list says what it
// is now, nothing is told beside the button once done.
const SAID_ABOVE = new Set(['disable', 'enable']);

// What `mic_setup_run` did, and whether it reports an error: `result`,
// what the change did, beside the button clicked (null when nothing it did
// is left to tell there); `notes`, what its check found, with what is
// wrong above the list; `text`, both, for a toast. `before`: the view the run
// started from, and `endpoints` the microphones it was given, to tell what
// its check found. `shown`: what the last check found, above the list when
// the run started; a run that fails found nothing, so it stays there,
// unless the state the failure reports says something new, which then
// shows in its place.
export function runMessage(action, response, before = null, endpoints = [], shown = []) {
  if (response && response.ok) {
    const found = action === 'install' || action === 'repair' ? checkNotes(before, response.view, endpoints) : null;
    if (found) {
      const result = found.equipped ? DONE[action] : null;
      return { text: [...found.notes, ...(result ? [result] : [])].join(' '), result, notes: found.notes, error: false };
    }
    const text = DONE[action] || 'C’est fait.';
    return { text, result: SAID_ABOVE.has(action) ? null : text, notes: [], error: false };
  }
  const reason = response && response.reason;
  const text = RUN_FAILURES[reason] || `L’opération sur le micro a échoué${reason ? ` (${reason})` : ''}.`;
  const said = response && response.view ? micSetupModel(response.view).status : '';
  const notes = said && said !== micSetupModel(before).status ? [] : shown;
  return { text, result: text, notes, error: true };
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
