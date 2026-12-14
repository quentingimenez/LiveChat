// Soundboard tab: pure model, no DOM and no IPC (tested in
// dev/tests/soundboard-model.test.mjs).
//
// The soundboard is the member's own, one per guild, served by the server
// (`/overlay/soundboard`, docs/rust/server-overlay.md §7.7): every board media
// that has a sound (audios, and the sound track of videos) is in it from the
// start, and the member sets categories, the order of the sounds, and each
// sound's volume and global shortcut. The shell's engine plays the sounds
// locally into the microphone.

export const VOLUME_MIN = 0;
export const VOLUME_MAX = 200;
export const VOLUME_DEFAULT = 100;
export const NAME_MAX_CHARS = 64;
export const DEFAULT_LIMITS = Object.freeze({ categories: 50 });

export const SORT_LABELS = {
  custom: 'Mon ordre',
  title: 'Titre',
  duration: 'Durée',
};

export const UNSORTED_LABEL = 'Sans catégorie';

// Errors of the soundboard API (§7.7), worded for the member.
export const ERROR_MESSAGES = {
  unauthorized: 'Cet appareil n’est plus reconnu par la guilde : appaire-le à nouveau.',
  read_only_session: 'Session en lecture seule : tu peux jouer tes sons, pas modifier la soundboard depuis cet appareil.',
  member_required: 'La soundboard est réservée aux membres de la guilde.',
  forbidden: 'Ton rôle ne permet pas de voir le board de cette guilde, ni donc la soundboard.',
  item_not_found: 'Ce média n’est plus sur le board de la guilde.',
  category_not_found: 'Cette catégorie n’existe plus : la soundboard a été rechargée.',
  invalid_payload: 'Valeur refusée par le serveur : un nom ou un raccourci fait 1 à 64 caractères, un volume va de 0 à 200 %.',
  not_audible: 'Ce média n’a pas de son à jouer.',
  accelerator_taken: 'Ce raccourci est déjà pris par un autre son ou une catégorie de ta soundboard.',
  category_name_taken: 'Tu as déjà une catégorie qui porte ce nom.',
  order_mismatch: 'La soundboard a changé sur un autre appareil : elle a été rechargée, refais le déplacement.',
  soundboard_categories_full: 'Tu as déjà 50 catégories, le maximum.',
};

// Refusals of the shell's engine. `not_cached` and `unknown_item` answer one
// sound (`soundboard_play`) and a pick among several (random, next,
// previous) alike: the message depends on what was asked. Nothing of a sound
// is kept on this device: it is fetched while it plays, so `not_cached` means
// the sound is not ready (the server still converts it, or it failed), never
// a file still coming to this device.
const NO_ENGINE_MESSAGE = 'Le moteur audio n’est pas prêt : vérifie le micro de la soundboard dans les Paramètres.';
const SOUND_MESSAGES = {
  // The engine's copy of the soundboard does not have it (yet).
  unknown_item: 'Ce son n’est pas encore synchronisé sur cet appareil : réessaie dans un instant.',
  // `pending`: the server still converts the media.
  not_cached: 'Ce son est encore en préparation sur le serveur : réessaie dans un instant.',
  // `failed` without a failed import: the overlay cannot read its file, or
  // the media has no file (a live).
  failed: 'Ce son ne peut pas être joué : son fichier est absent ou illisible par l’overlay.',
  // The server's import of the media failed: no device will ever play it.
  importFailed: 'L’import de ce média n’a pas abouti : il ne peut pas être joué.',
};
const PICK_MESSAGES = {
  empty: 'Ta soundboard n’a aucun son : aucun média du board n’a de son.',
  emptyCategory: 'Cette catégorie n’a aucun son.',
  // The soundboard shown has sounds, the engine's copy none yet.
  unknown_item: 'Les sons ne sont pas encore synchronisés sur cet appareil : réessaie dans un instant.',
  not_cached: 'Aucun son n’est prêt : ils sont en préparation sur le serveur ou indisponibles.',
  notCachedCategory: 'Aucun son de cette catégorie n’est prêt : ils sont en préparation sur le serveur ou indisponibles.',
};

// Where a shortcut already lives (`source` of the shell's shortcut plan).
export const SOURCE_LABELS = {
  manual_reload: 'rechargement manuel de l’overlay',
  shortcut: 'raccourci de l’overlay dans Paramètres',
  soundboard_local: 'commande de la soundboard dans Paramètres',
  media_binding: 'raccourci du board',
  soundboard_sound: 'son de ta soundboard',
  soundboard_category: 'son aléatoire d’une catégorie',
};

const SOUNDBOARD_SOURCES = new Set(['soundboard_sound', 'soundboard_category']);
const CACHE_STATES = new Set(['ready', 'pending', 'failed']);

function list(value) {
  return Array.isArray(value) ? value : [];
}

function positionOf(value) {
  const position = Number(value && value.position);
  return Number.isFinite(position) ? position : 0;
}

function byPosition(left, right) {
  return positionOf(left) - positionOf(right);
}

// Accents and case out, for the search.
function folded(text) {
  return String(text || '')
    .normalize('NFD')
    .replace(/[̀-ͯ]/g, '')
    .toLowerCase();
}

export function titleOf(entry) {
  return (entry && entry.item && entry.item.title) || 'Sans titre';
}

function limitsOf(value) {
  const categories = Number(value && value.categories);
  return {
    categories: Number.isInteger(categories) && categories > 0 ? categories : DEFAULT_LIMITS.categories,
  };
}

// The GET answer in the member's order. A sound whose category is not in the
// answer is shown unsorted rather than lost.
export function normalizeSoundboard(body) {
  const source = body && typeof body === 'object' ? body : {};
  const categories = list(source.categories).filter((category) => category && category.id).sort(byPosition);
  const known = new Set(categories.map((category) => category.id));
  const entries = list(source.entries)
    .filter((entry) => entry && entry.itemId)
    .map((entry) => ({ ...entry, categoryId: known.has(entry.categoryId) ? entry.categoryId : null }))
    .sort(byPosition);
  return {
    guildId: source.guildId || null,
    categories,
    entries,
    limits: limitsOf(source.limits),
  };
}

export function clampVolume(value) {
  // Number() reads these two as 0; anything else not a number is NaN.
  if (value === null || value === '') {
    return VOLUME_DEFAULT;
  }
  const number = Number(value);
  if (!Number.isFinite(number)) {
    return VOLUME_DEFAULT;
  }
  return Math.min(VOLUME_MAX, Math.max(VOLUME_MIN, Math.round(number)));
}

export function formatVolume(volume) {
  return `${clampVolume(volume)} %`;
}

// Body of `PUT /overlay/soundboard/entries/{itemId}`. The server writes every
// setting of the sound and resets an absent one, so a body made for one change
// carries the two others as they are.
export function entryBody(entry, patch = {}) {
  const next = {
    categoryId: entry.categoryId ?? null,
    volume: entry.volume,
    accelerator: entry.accelerator ?? null,
  };
  for (const key of ['categoryId', 'volume', 'accelerator']) {
    if (patch[key] !== undefined) {
      next[key] = patch[key];
    }
  }
  next.volume = clampVolume(next.volume);
  return next;
}

// Sounds grouped by category, in the categories' order, unsorted ones last.
function grouped(soundboard) {
  const groups = soundboard.categories.map((category) => ({
    id: category.id,
    category,
    entries: soundboard.entries.filter((entry) => entry.categoryId === category.id),
  }));
  const known = new Set(soundboard.categories.map((category) => category.id));
  groups.push({ id: null, category: null, entries: soundboard.entries.filter((entry) => !known.has(entry.categoryId)) });
  return groups;
}

function filtering(viewOptions) {
  return Boolean(folded(viewOptions.search).trim()) || Boolean(viewOptions.favorites);
}

function durationOf(entry) {
  const seconds = Number(entry.item && entry.item.durationSec);
  return entry.item && entry.item.durationSec !== null && Number.isFinite(seconds) ? seconds : Number.POSITIVE_INFINITY;
}

const SORTS = {
  title: (left, right) => titleOf(left).localeCompare(titleOf(right), 'fr', { sensitivity: 'base', numeric: true }),
  duration: (left, right) => durationOf(left) - durationOf(right),
};

// The sections shown: search, favorites, then the sort inside each section.
// Unfiltered, every category stays (an empty one is where a sound is dropped)
// and « Sans catégorie » only when it holds sounds; a filter hides every
// empty section.
export function sections(soundboard, viewOptions = {}) {
  const needle = folded(viewOptions.search).trim();
  const filtered = filtering(viewOptions);
  const sort = SORTS[viewOptions.sort] || null;
  return grouped(soundboard)
    .map((group) => {
      const entries = group.entries.filter((entry) => {
        if (viewOptions.favorites && !(entry.item && entry.item.favorite)) {
          return false;
        }
        return !needle || folded(titleOf(entry)).includes(needle);
      });
      if (sort) {
        entries.sort(sort);
      }
      return { ...group, entries };
    })
    .filter((group) => (filtered || group.id === null ? group.entries.length > 0 : true));
}

// A drag is only meaningful on the member's own order, as stored.
export function canReorder(viewOptions, access) {
  return access === 'full' && (viewOptions.sort || 'custom') === 'custom' && !filtering(viewOptions);
}

// Body of `PUT /overlay/soundboard/order`: every category and every sound once,
// the sounds grouped like the screen shows them.
export function orderBody(soundboard) {
  return {
    categories: soundboard.categories.map((category) => category.id),
    entries: grouped(soundboard).flatMap((group) => group.entries.map((entry) => entry.itemId)),
  };
}

// Positions rewritten from the grouped order: a re-read paints the same order.
function renumbered(categories, groups) {
  return {
    categories: categories.map((category, position) => ({ ...category, position })),
    entries: groups.flatMap((group) => group.entries).map((entry, position) => ({ ...entry, position })),
  };
}

// Moves a sound into `categoryId` (null: unsorted), before `beforeItemId`
// (null: at the end). Returns `{ soundboard, categoryChanged }`, or null when
// nothing would change or a target is unknown.
export function moveEntry(soundboard, itemId, target) {
  const moving = soundboard.entries.find((entry) => entry.itemId === itemId);
  const categoryId = target && target.categoryId !== undefined ? target.categoryId : null;
  const beforeItemId = (target && target.beforeItemId) || null;
  if (!moving) {
    return null;
  }
  if (categoryId !== null && !soundboard.categories.some((category) => category.id === categoryId)) {
    return null;
  }
  const groups = grouped(soundboard).map((group) => ({ ...group, entries: group.entries.filter((entry) => entry.itemId !== itemId) }));
  const destination = groups.find((group) => group.id === categoryId);
  const index = beforeItemId === null ? destination.entries.length : destination.entries.findIndex((entry) => entry.itemId === beforeItemId);
  if (index === -1) {
    return null;
  }
  const before = orderBody(soundboard).entries.join('\n');
  destination.entries.splice(index, 0, { ...moving, categoryId });
  const next = { ...soundboard, ...renumbered(soundboard.categories, groups) };
  const categoryChanged = (moving.categoryId ?? null) !== categoryId;
  if (!categoryChanged && orderBody(next).entries.join('\n') === before) {
    return null;
  }
  return { soundboard: next, categoryChanged };
}

// Moves a category before `beforeCategoryId` (null: last), or null.
export function moveCategory(soundboard, categoryId, beforeCategoryId) {
  const moving = soundboard.categories.find((category) => category.id === categoryId);
  if (!moving) {
    return null;
  }
  const rest = soundboard.categories.filter((category) => category.id !== categoryId);
  const index = beforeCategoryId === null ? rest.length : rest.findIndex((category) => category.id === beforeCategoryId);
  if (index === -1) {
    return null;
  }
  rest.splice(index, 0, moving);
  if (rest.every((category, position) => category.id === soundboard.categories[position].id)) {
    return null;
  }
  const reordered = { ...soundboard, categories: rest };
  return { ...reordered, ...renumbered(rest, grouped(reordered)) };
}

// The move of one place up (-1) or down (+1) inside the sound's section, as a
// `moveEntry` target, or null at an edge.
export function stepEntry(soundboard, itemId, delta) {
  const group = grouped(soundboard).find((candidate) => candidate.entries.some((entry) => entry.itemId === itemId));
  if (!group) {
    return null;
  }
  const index = group.entries.findIndex((entry) => entry.itemId === itemId);
  const target = index + delta;
  if (target < 0 || target >= group.entries.length) {
    return null;
  }
  const others = group.entries.filter((entry) => entry.itemId !== itemId);
  const before = others[target];
  return { categoryId: group.id, beforeItemId: before ? before.itemId : null };
}

// The move of a category one place, as a `moveCategory` target, or null.
export function stepCategory(soundboard, categoryId, delta) {
  const index = soundboard.categories.findIndex((category) => category.id === categoryId);
  const target = index + delta;
  if (index === -1 || target < 0 || target >= soundboard.categories.length) {
    return null;
  }
  const others = soundboard.categories.filter((category) => category.id !== categoryId);
  const before = others[target];
  return { beforeCategoryId: before ? before.id : null };
}

// What the member may do with the tab:
//  - 'unavailable': a guest, a device without member, or a role that cannot
//    view the board (the server refuses the read);
//  - 'readonly': a read-only session (or the server said so on a write):
//    playing stays possible, the soundboard cannot change;
//  - 'full'.
export function accessOf(context = {}) {
  if (context.role === 'guest' || context.errorCode === 'member_required' || context.errorCode === 'forbidden') {
    return 'unavailable';
  }
  if (context.guestMode || context.sessionMode === 'invite_read_only' || context.readOnlyRefused) {
    return 'readonly';
  }
  return 'full';
}

export function unavailableMessage(code) {
  return code === 'forbidden' ? ERROR_MESSAGES.forbidden : ERROR_MESSAGES.member_required;
}

export function errorMessage(error) {
  if (typeof error === 'string' && error) {
    return error;
  }
  if (error && ERROR_MESSAGES[error.code]) {
    return ERROR_MESSAGES[error.code];
  }
  return (error && error.message) || 'Action impossible.';
}

// Code of a refused shell command: Tauri rejects with the command's error
// string; a test or another caller may hand an Error or an object.
export function commandErrorCode(error) {
  if (typeof error === 'string') {
    return error.trim();
  }
  if (error && typeof error.code === 'string') {
    return error.code;
  }
  if (error && typeof error.message === 'string') {
    return error.message.trim();
  }
  return null;
}

// `context`: `pick` for random, next and previous, `category` when the pick
// keeps to one category, `empty` when the soundboard (or that category) shown
// has no sound, `failed` when the sound asked cannot be played (its file is
// missing or unreadable by the overlay), `importFailed` when it is because
// the server's import of the media failed.
export function playErrorMessage(code, context = {}) {
  if (code === 'no_engine') {
    return NO_ENGINE_MESSAGE;
  }
  if (context.pick && code === 'unknown_item') {
    if (context.empty) {
      return context.category ? PICK_MESSAGES.emptyCategory : PICK_MESSAGES.empty;
    }
    return PICK_MESSAGES.unknown_item;
  }
  if (context.pick && code === 'not_cached') {
    return context.category ? PICK_MESSAGES.notCachedCategory : PICK_MESSAGES.not_cached;
  }
  if (code === 'not_cached' && context.importFailed) {
    return SOUND_MESSAGES.importFailed;
  }
  if (code === 'not_cached' && context.failed) {
    return SOUND_MESSAGES.failed;
  }
  return SOUND_MESSAGES[code] || 'Lecture impossible.';
}

// Message of a `soundboard_check_accelerator` refusal, or null when the
// shortcut is free. A missing or unreadable answer refuses: a shortcut is
// never saved unchecked.
export function checkRefusal(result) {
  if (result && result.ok === true) {
    return null;
  }
  const conflict = result && result.conflict;
  if (!conflict) {
    return 'Impossible de vérifier ce raccourci : réessaie dans un instant.';
  }
  const where = SOURCE_LABELS[conflict.source] || 'autre raccourci de LiveChat';
  return conflict.label
    ? `Ce raccourci est déjà pris par « ${conflict.label} » (${where}).`
    : `Ce raccourci est déjà pris (${where}).`;
}

// Shortcuts of the soundboard that the shell could not register.
export function lostShortcuts(conflicts) {
  return list(conflicts).filter((conflict) => conflict && SOUNDBOARD_SOURCES.has(conflict.source));
}

export function conflictFor(conflicts, target) {
  return (
    lostShortcuts(conflicts).find((conflict) =>
      target.itemId !== undefined
        ? conflict.source === 'soundboard_sound' && conflict.itemId === target.itemId
        : conflict.source === 'soundboard_category' && conflict.categoryId === target.categoryId,
    ) || null
  );
}

export function lostReason(conflict) {
  if (conflict && conflict.reason === 'os_refused') {
    return 'Windows refuse ce raccourci : une autre application l’utilise déjà.';
  }
  if (conflict && conflict.winner) {
    return `Inactif : pris par « ${conflict.winner} ».`;
  }
  return 'Inactif : pris par un autre raccourci de LiveChat.';
}

function playingList(playback) {
  return playback && Array.isArray(playback.playing) ? playback.playing.filter((entry) => entry && entry.itemId) : [];
}

function withProgress(entry) {
  const durationMs = Number(entry.durationMs) || 0;
  const positionMs = Number(entry.positionMs) || 0;
  const progress = durationMs > 0 ? Math.min(1, Math.max(0, positionMs / durationMs)) : 0;
  return { positionMs, durationMs, paused: Boolean(entry.paused), progress };
}

// How a sound plays now (its newest copy when several overlap), or null.
export function playingOf(playback, itemId) {
  const copies = playingList(playback).filter((entry) => entry.itemId === itemId);
  return copies.length > 0 ? withProgress(copies[copies.length - 1]) : null;
}

// The transport bar: the newest sound, how many play, and the mode.
export function transportState(playback) {
  const playing = playingList(playback);
  const last = playing[playing.length - 1];
  return {
    active: playing.length > 0,
    paused: playing.length > 0 && playing.every((entry) => entry.paused),
    count: playing.length,
    current: last ? { itemId: last.itemId, ...withProgress(last) } : null,
    mode: playback && playback.mode === 'overlap' ? 'overlap' : 'cut',
  };
}

export function cacheStateOf(cache, itemId) {
  const value = cache && cache.items ? cache.items[itemId] : null;
  return CACHE_STATES.has(value) ? value : null;
}

// What the pad of `entry` says of its sound (fetched while it plays, never
// kept here): `pending` a media the server still converts, `failed` a file
// missing or unreadable by the overlay, `importFailed` a media whose import
// failed on the server (`item.failed`), which no device will play; null when
// it is ready or not known yet.
export function padCacheState(cache, entry) {
  const value = cacheStateOf(cache, entry && entry.itemId);
  if (value === 'failed' && importFailedEntry(entry)) {
    return 'importFailed';
  }
  return value === 'pending' || value === 'failed' ? value : null;
}

// How many pads say each of [`padCacheState`]'s states.
export function cacheSummary(cache, entries) {
  const summary = { pending: 0, failed: 0, importFailed: 0 };
  for (const entry of list(entries)) {
    const value = padCacheState(cache, entry);
    if (value) {
      summary[value] += 1;
    }
  }
  return summary;
}

// The server could not import the media of this sound.
export function importFailedEntry(entry) {
  return Boolean(entry && entry.item && entry.item.failed === true);
}

// A category name as the server takes it: trimmed, 1 to 64 characters, no
// control character.
export function validCategoryName(value) {
  if (typeof value !== 'string') {
    return { ok: false, message: 'Donne un nom à la catégorie.' };
  }
  const name = value.trim();
  if (!name) {
    return { ok: false, message: 'Donne un nom à la catégorie.' };
  }
  if ([...name].length > NAME_MAX_CHARS) {
    return { ok: false, message: `Un nom de catégorie fait ${NAME_MAX_CHARS} caractères au plus.` };
  }
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f-\u009f]/.test(name)) {
    return { ok: false, message: 'Ce nom contient un caractère invisible : retape-le.' };
  }
  return { ok: true, name };
}
