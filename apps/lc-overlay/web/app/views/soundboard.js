// « Soundboard » tab of the board window: the sounds of the active guild's
// board (every media with a sound, there from the start), sorted by the member
// and played into the real microphone by the shell's engine.
//
// - Data: views/soundboard-store.js over `/overlay/soundboard` (§7.7 of
//   docs/rust/server-overlay.md), through `guild_api`.
// - Playback: the engine commands `soundboard_*`; its state arrives with
//   `overlay://soundboard-playback` and `overlay://soundboard-cache`, and is
//   painted in place (the pads are not rebuilt ten times a second).
// - Shortcuts: checked by `soundboard_check_accelerator` before they are
//   saved; those the shell could not register come with
//   `overlay://shortcut-conflicts` and are marked, and counted on the tab.
// - One sound's settings open in the board's own detail window
//   (views/media-detail.js, without its hover preview): the pad is the origin
//   of the window, its information column is built here.
//
// The view never imports the router or the header: they subscribe with
// `subscribeSoundboard`, which keeps this module loadable on its own (the
// node tests paint it over a fake DOM).

import { apiForGuild } from '../core/api.js';
import { acceleratorFromEvent, cancelsCapture, typingKeyWarning, UNSUPPORTED_KEY, UNSUPPORTED_KEY_MESSAGE } from '../core/accelerators.js';
import { contextMenuOpen, openContextMenu } from '../core/contextmenu.js';
import { h, icon, registerIcons, resetOnDoubleClick } from '../core/dom.js';
import { formatDuration } from '../core/format.js';
import { itemTitle } from '../core/item-title.js';
import { invoke, listen } from '../core/ipc.js';
import { micBanner } from '../core/mic-setup.js';
import { loadMicView, micView, micViewLoading, onMicView } from '../core/mic-state.js';
import { bindRangeFill } from '../core/range-fill.js';
import { capturedKeyLabel, forgetShortcutLabel, shortcutLabel, writeShortcutLabel } from '../core/shortcut-labels.js';
import { MODE_OPTIONS } from '../core/sound-engine.js';
import { activeGuild, state } from '../core/state.js';
import { notify } from '../core/toast.js';
import { confirmDialog, openDialog } from '../core/ui.js';
import {
  cacheSummary,
  canReorder,
  conflictFor,
  formatVolume,
  lostReason,
  lostShortcuts,
  padCacheState,
  playingOf,
  sections,
  SORT_LABELS,
  stepCategory,
  stepEntry,
  titleOf as entryTitle,
  transportState,
  unavailableMessage,
  UNSORTED_LABEL,
  VOLUME_DEFAULT,
  VOLUME_MAX,
  VOLUME_MIN,
} from './soundboard-model.js';
import { createMediaDetail } from './media-detail.js';
import { createSoundboardStore } from './soundboard-store.js';

registerIcons({
  shuffle: 'M4 7h3c4 0 6 10 10 10h3M17 14l3 3-3 3M4 17h3c1.6 0 2.8-1.6 3.9-3.6M13.1 9.6C14.2 8 15.4 7 17 7h3M17 4l3 3-3 3',
  'skip-back': 'M6 5v14M18 6l-9 6 9 6z',
  'skip-forward': 'M18 5v14M6 6l9 6-9 6z',
  replay: 'M4 12a8 8 0 1 0 2.3-5.7M4 4v4h4',
  warning: 'M12 4l9 16H3zM12 10v4M12 17.5v.5',
});

const DROP_TYPE = 'application/x-livechat-sound';

// How sounds mix, in the words of the engine settings.
function modeLabel(mode) {
  return MODE_OPTIONS.find((option) => option.value === mode).label;
}

// The active guild as the store needs it.
function soundboardContext() {
  const guild = activeGuild();
  if (!guild) {
    return { guildId: null };
  }
  const role = (state.info && state.info.member && state.info.member.role) || guild.membership.role;
  return {
    guildId: guild.membership.guildId,
    role,
    guestMode: Boolean(guild.membership.guestMode),
    sessionMode: guild.connection ? guild.connection.sessionMode : null,
  };
}

const store = createSoundboardStore({
  request: (guildId, method, path, body) => apiForGuild(guildId, method, path, body),
  command: (name, payload) => invoke(name, { payload }),
  context: soundboardContext,
});

// --- view state ---

const viewOptions = { search: '', favorites: false, sort: 'custom' };
// Shortcut being recorded: `{ kind: 'item' | 'category', id }`.
let capture = null;
// What is being dragged: `{ kind: 'entry' | 'category', id }`.
let dragging = null;
// Guild whose engine state was last read.
let realtimeGuildId;

// The window of one sound's settings: the board's detail window, grown from
// the sound's pad. It has no hover preview here: nothing feeds it hoverCard.
// Declared before the store's first events can repaint (see syncDetail).
const mediaDetail = createMediaDetail({
  view: () => document.getElementById('view'),
  thumb: '.sb-pad-art',
  // A repaint replaces the pads: the window finds its pad again to close on it.
  cardFor: (itemId) => padOf(itemId),
  describe: (itemId) => describeSound(itemId),
  onClose: (itemId) => {
    // A newer window may already be open while this one fades out.
    if (mediaDetail.openId()) {
      return;
    }
    // Closing the window while it records a shortcut stops the recording: the
    // control that shows it is gone. (Opening a window already ended any other.)
    if (capture) {
      capture = null;
      repaint();
    }
    // The focus comes back to the sound's settings button.
    const active = document.activeElement;
    if (!active || active === document.body) {
      const pad = padOf(itemId);
      const more = pad ? pad.querySelector('.sb-pad-more') : null;
      if (more) {
        more.focus();
      }
    }
  },
});

const subscribers = new Set();

// The router and the header repaint through this: `kind` is 'data' (the
// soundboard changed), 'conflicts' (lost shortcuts) or 'view' (a local choice
// such as the filters).
export function subscribeSoundboard(listener) {
  subscribers.add(listener);
  return () => subscribers.delete(listener);
}

function repaint(kind = 'view') {
  // A repaint replaces the whole tab: the control that had the focus (the
  // search field, a setting of the sound's window: its `data-focus-key`) keeps
  // it, so typing or a keyboard change goes on; the search field keeps its
  // caret.
  const active = document.activeElement;
  const key = active && active.dataset ? active.dataset.focusKey : null;
  const caret = key === 'search' ? active.selectionStart : null;
  for (const listener of [...subscribers]) {
    listener(kind);
  }
  // The window lives outside the tab: it is rebuilt here, before the focus
  // goes back to the control that had it.
  syncDetail();
  if (key) {
    const field = document.querySelector(`[data-focus-key="${key}"]`);
    if (field && field !== active) {
      field.focus();
      if (caret !== null) {
        field.setSelectionRange(caret, caret);
      }
    }
  }
}

store.subscribe((kind) => {
  if (kind === 'playback') {
    syncPlayback();
  } else if (kind === 'cache') {
    syncCache();
  } else {
    repaint(kind);
  }
});

listen('overlay://soundboard-playback', (payload) => store.applyPlayback(payload));
listen('overlay://soundboard-cache', (payload) => store.applyCache(payload));
listen('overlay://shortcut-conflicts', (payload) => store.applyConflicts(payload));
listen('overlay://soundboard-changed', (payload) => store.handleSoundboardChanged(payload));
listen('overlay://board-changed', (payload) => store.handleBoardChanged(payload));
// The tab's badge shows the lost shortcuts before the tab is ever opened.
store.refreshRealtime();

// The microphone banner follows the state the settings section changes.
onMicView(() => repaint());

function soundboardShows() {
  return state.page === 'guild' && Boolean(state.activeGuildId) && state.tab === 'soundboard';
}

// Windows may change the microphones at any time (one unplugged, the
// component taken off by a driver update): the banner's state is read again
// each time the tab shows (the router calls this), when the window comes
// back to the front, and when the shell says Windows changed the capture
// devices (`overlay://mic-devices-changed`) while the tab shows, one read
// at a time; one asked for during a read is dropped if the tab no longer
// shows when that read ends.
export function soundboardShown() {
  loadMicView(soundboardShows);
}

function rereadIfShown() {
  if (soundboardShows()) {
    loadMicView(soundboardShows);
  }
}

window.addEventListener('focus', rereadIfShown);
listen('overlay://mic-devices-changed', rereadIfShown);

// « Régler » of the microphone banner opens the settings on the microphone
// section: the router gives the way there, so this module never imports the
// settings page.
let openMicSettings = () => {};

export function setMicSettingsOpener(open) {
  openMicSettings = open;
}

// Why the sounds do not reach any microphone, with the way to set it.
function micBannerNode() {
  if (!micView() && !micViewLoading()) {
    queueMicrotask(loadMicView);
  }
  const banner = micBanner(micView());
  if (!banner) {
    return null;
  }
  return h(
    'div',
    { class: 'board-banner sb-mic', role: 'status' },
    h('span', null, banner.text),
    h('button', { class: 'btn is-quiet', type: 'button', onClick: () => openMicSettings() }, banner.action),
  );
}

// Count shown on the tab: the soundboard shortcuts the shell could not
// register. A tab the member cannot use (a guest) carries no badge.
export function soundboardTabCount() {
  return store.access() === 'unavailable' ? 0 : store.lostCount();
}

// The active guild's sounds, in the board's order, for the « Jouer » list of
// the settings: `[{ id, label }]`, empty without a guild or before they load
// (subscribeSoundboard says when they land).
export function soundboardSounds() {
  store.ensureLoaded();
  const { guildId } = soundboardContext();
  if (!guildId || store.guildId !== guildId || store.access() === 'unavailable') {
    return [];
  }
  return store.soundboard.entries.map((entry) => ({ id: entry.itemId, label: titleOf(entry) }));
}

// Previews a sound in the headphones only (the settings' test sound), a
// failure said in a toast.
export function previewSoundboardSound(itemId) {
  return store.preview(itemId).then((result) => show(result));
}

// Reset between node tests: a fresh guild, view options and engine state.
export function resetSoundboardForTests() {
  viewOptions.search = '';
  viewOptions.favorites = false;
  viewOptions.sort = 'custom';
  mediaDetail.closeDetail();
  capture = null;
  dragging = null;
  realtimeGuildId = undefined;
  store.guildId = null;
  store.loaded = false;
  store.loading = false;
  store.error = null;
  store.errorCode = null;
  store.applyPlayback(null);
  store.applyCache(null);
  store.applyConflicts([]);
}

function show(result, success) {
  if (result && result.ok) {
    if (success) {
      notify(success);
    }
  } else if (result && result.message) {
    notify(result.message, true);
  }
  return result;
}

// A sound's name, as the board shows it: its title, or for an untitled media
// the host of its link (the server's summary has no link).
function titleOf(entry) {
  if (entry && entry.item && entry.item.title) {
    return entry.item.title;
  }
  const item = entry ? state.items.find((value) => value.id === entry.itemId) : null;
  return item ? itemTitle(item) : entryTitle(entry);
}

function entryOf(itemId) {
  return store.soundboard.entries.find((entry) => entry.itemId === itemId) || null;
}

// --- playback ---

function playSound(entry) {
  return store.play(entry.itemId).then((result) => show(result));
}

function transportButton(action, label, iconName) {
  return h(
    'button',
    {
      class: 'btn is-quiet icon-btn sb-transport-btn',
      type: 'button',
      'data-action': action,
      title: label,
      'aria-label': label,
      onClick: () => (action === 'random' ? store.random(null) : store.transport(action)).then((result) => show(result)),
    },
    icon(iconName),
  );
}

// What each bar showed last: the sound (null while empty) and its ratio.
const shownFills = new WeakMap();

// A bar moves with a scale and the stylesheet interpolates it between two
// pushes of the engine, which makes the movement continuous (a width would be
// laid out at each push and move in steps). Only a forward move of the same
// sound is interpolated: the first paint, a stop, a replay or another sound
// put the bar where it belongs at once instead of sliding across it.
function paintFill(fill, itemId, voice) {
  const ratio = voice ? voice.progress : 0;
  const key = voice ? itemId : null;
  const before = shownFills.get(fill);
  const continues = Boolean(before) && before.key === key && ratio >= before.ratio;
  fill.classList.toggle('is-instant', !continues);
  fill.style.transform = `scaleX(${ratio})`;
  shownFills.set(fill, { key, ratio });
}

function clockLabel(ms) {
  return formatDuration(Math.round(ms / 1000)) || '0:00';
}

// The control room bar: what plays into the microphone now, and the engine's
// buttons. Painted in place by `syncTransport`.
function transportBar() {
  const node = h(
    'div',
    { class: 'sb-transport', role: 'group', 'aria-label': 'Lecture de la soundboard' },
    h(
      'div',
      { class: 'sb-now' },
      h('span', { class: 'sb-now-dot', 'aria-hidden': 'true' }),
      h(
        'div',
        { class: 'sb-now-text' },
        h('span', { class: 'sb-now-title' }),
        h('span', { class: 'sb-now-time' }),
      ),
      h('span', { class: 'sb-now-count' }),
      h('span', { class: 'sb-now-bar', 'aria-hidden': 'true' }, h('span', { class: 'sb-now-fill' })),
    ),
    h(
      'div',
      { class: 'sb-transport-buttons' },
      transportButton('previous', 'Son précédent', 'skip-back'),
      transportButton('pause_toggle', 'Pause ou reprise', 'pause'),
      transportButton('stop', 'Arrêter les sons', 'stop'),
      transportButton('replay', 'Rejouer le dernier son', 'replay'),
      transportButton('next', 'Son suivant', 'skip-forward'),
      transportButton('random', 'Son aléatoire de toute la soundboard', 'shuffle'),
    ),
  );
  syncTransport(node);
  return node;
}

function syncTransport(node = document.querySelector('.sb-transport')) {
  if (!node) {
    return;
  }
  const transport = transportState(store.playback);
  const current = transport.current ? entryOf(transport.current.itemId) : null;
  node.classList.toggle('is-live', transport.active && !transport.paused);
  node.classList.toggle('is-paused', transport.paused);
  node.querySelector('.sb-now-title').textContent = transport.active ? (current ? titleOf(current) : 'Son hors de cette soundboard') : 'Aucun son en cours';
  node.querySelector('.sb-now-time').textContent = transport.current
    ? `${clockLabel(transport.current.positionMs)} / ${clockLabel(transport.current.durationMs)}${transport.paused ? ' · en pause' : ''}`
    : 'Clique sur un son pour le jouer dans ton micro.';
  node.querySelector('.sb-now-count').textContent = transport.count > 1 ? `+${transport.count - 1}` : '';
  paintFill(node.querySelector('.sb-now-fill'), transport.current && transport.current.itemId, transport.current);
  const mode = document.querySelector('.sb-mode');
  if (mode) {
    mode.textContent = modeLabel(transport.mode);
  }
  const pause = node.querySelector('[data-action="pause_toggle"]');
  pause.replaceChildren(icon(transport.paused ? 'play' : 'pause'));
  pause.setAttribute('aria-label', transport.paused ? 'Reprendre' : 'Pause');
  pause.title = transport.paused ? 'Reprendre' : 'Pause';
}

function syncPad(node) {
  const itemId = node.dataset.itemId;
  const playing = playingOf(store.playback, itemId);
  node.classList.toggle('is-playing', Boolean(playing) && !playing.paused);
  node.classList.toggle('is-paused', Boolean(playing) && playing.paused);
  const fill = node.querySelector('.sb-pad-progress-fill');
  if (fill) {
    paintFill(fill, itemId, playing);
  }
  // Said like the status line: a failed import is not a file the overlay
  // cannot read.
  const cached = padCacheState(store.cache, entryOf(itemId));
  node.classList.toggle('is-pending', cached === 'pending');
  node.classList.toggle('is-failed', cached === 'failed');
  node.classList.toggle('is-import-failed', cached === 'importFailed');
}

function syncPlayback() {
  for (const node of document.querySelectorAll('.sb-pad')) {
    syncPad(node);
  }
  syncTransport();
}

function cacheText() {
  const summary = cacheSummary(store.cache, store.soundboard.entries);
  const parts = [];
  if (summary.pending > 0) {
    parts.push(`${summary.pending} son${summary.pending > 1 ? 's' : ''} en préparation`);
  }
  if (summary.failed > 0) {
    parts.push(`${summary.failed} indisponible${summary.failed > 1 ? 's' : ''}`);
  }
  if (summary.importFailed > 0) {
    const plural = summary.importFailed > 1 ? 's' : '';
    parts.push(`${summary.importFailed} import${plural} échoué${plural}`);
  }
  return parts.join(', ');
}

function syncCache() {
  for (const node of document.querySelectorAll('.sb-pad')) {
    syncPad(node);
  }
  const status = document.querySelector('.sb-cache');
  if (status) {
    status.textContent = cacheText();
  }
}

// --- shortcuts ---

function startCapture(kind, id) {
  capture = { kind, id };
  repaint();
}

function stopCapture() {
  capture = null;
  repaint();
}

async function saveCapturedShortcut(target, accelerator, keyLabel) {
  const result =
    target.kind === 'item' ? await store.setShortcut(target.id, accelerator) : await store.setCategoryShortcut(target.id, accelerator);
  if (result.ok && accelerator) {
    if (keyLabel) {
      writeShortcutLabel(accelerator, keyLabel);
    } else {
      forgetShortcutLabel(accelerator);
    }
  }
  show(result);
  repaint();
}

function onKeydown(event) {
  const onTab = state.page === 'guild' && state.tab === 'soundboard';
  if (capture && onTab) {
    event.preventDefault();
    event.stopPropagation();
    if (cancelsCapture(event)) {
      stopCapture();
      return;
    }
    const accelerator = acceleratorFromEvent(event);
    if (accelerator === null) {
      return;
    }
    if (accelerator === UNSUPPORTED_KEY) {
      notify(UNSUPPORTED_KEY_MESSAGE, true);
      return;
    }
    const warning = typingKeyWarning(accelerator);
    if (warning) {
      notify(warning);
    }
    const target = capture;
    capture = null;
    saveCapturedShortcut(target, accelerator, capturedKeyLabel(event));
    return;
  }
  capture = null;
  const dialogRoot = document.getElementById('dialog-root');
  if (
    onTab &&
    event.key === 'Escape' &&
    mediaDetail.openId() &&
    !contextMenuOpen() &&
    !(dialogRoot && dialogRoot.children.length > 0)
  ) {
    mediaDetail.closeDetail();
  }
}

// The capture listens on the window, before the page: Escape and the keys of
// the combination must not reach anything else while it records.
window.addEventListener('keydown', onKeydown, true);

// Whether this sound's (`item`) or category's shortcut is being recorded.
function isCapturing(kind, id) {
  return Boolean(capture && capture.kind === kind && capture.id === id);
}

function shortcutField({ kind, id, accelerator, lost, editable }) {
  if (isCapturing(kind, id)) {
    return h(
      'div',
      { class: 'sb-shortcut-field' },
      h('button', { class: 'shortcut-key is-capturing sb-shortcut', type: 'button', title: 'Annuler', onClick: stopCapture }, 'Appuie sur une touche…', h('kbd', null, 'Échap')),
    );
  }
  return h(
    'div',
    { class: 'sb-shortcut-field' },
    accelerator
      ? h(
          'button',
          {
            class: `shortcut-key sb-shortcut${lost ? ' is-lost' : ''}`,
            type: 'button',
            disabled: !editable,
            title: lost ? lostReason(lost) : editable ? 'Changer le raccourci' : null,
            onClick: () => startCapture(kind, id),
          },
          lost ? icon('warning') : null,
          h('kbd', null, shortcutLabel(accelerator)),
          editable ? icon('edit') : null,
        )
      : h(
          'button',
          { class: 'shortcut-key is-empty sb-shortcut', type: 'button', disabled: !editable, onClick: () => startCapture(kind, id) },
          icon('plus'),
          'Définir',
        ),
    accelerator && editable
      ? h(
          'button',
          {
            class: 'btn is-quiet icon-btn sb-shortcut-clear',
            type: 'button',
            title: 'Retirer le raccourci',
            'aria-label': 'Retirer le raccourci',
            onClick: () => saveCapturedShortcut({ kind, id }, null, null),
          },
          icon('close'),
        )
      : null,
    lost ? h('p', { class: 'sb-lost-reason' }, lostReason(lost)) : null,
  );
}

function openLostDialog() {
  const lost = lostShortcuts(store.conflicts);
  openDialog((close) => [
    h('h2', null, lost.length > 1 ? `${lost.length} raccourcis inactifs` : 'Un raccourci inactif'),
    h('p', { class: 'hint' }, 'Ces raccourcis sont enregistrés dans ta soundboard mais ne marchent pas sur cet ordinateur. Change-les pour les réactiver.'),
    h(
      'ul',
      { class: 'sb-lost-list' },
      lost.map((conflict) => {
        const entry = entryOf(conflict.itemId);
        const category = store.soundboard.categories.find((value) => value.id === conflict.categoryId);
        const name = entry ? titleOf(entry) : category ? `Aléatoire : ${category.name}` : 'Raccourci inconnu';
        return h(
          'li',
          null,
          h('kbd', null, shortcutLabel(conflict.accelerator)),
          h('span', { class: 'sb-lost-name' }, name),
          h('span', { class: 'sb-lost-why' }, lostReason(conflict)),
          entry && store.access() === 'full'
            ? h(
                'button',
                {
                  class: 'btn is-quiet',
                  type: 'button',
                  onClick: () => {
                    close();
                    openSoundDetail(entry.itemId);
                  },
                },
                'Modifier',
              )
            : null,
        );
      }),
    ),
    h('div', { class: 'actions' }, h('button', { class: 'btn', type: 'button', onClick: close }, 'Fermer')),
  ]);
}

// --- detail window ---

// Opens the window of one sound's settings on its pad. A sound the search or
// the favorites filter hides has no pad: the filters are cleared so it shows.
function openSoundDetail(itemId) {
  if (capture) {
    capture = null;
    repaint();
  }
  let pad = padOf(itemId);
  if (!pad) {
    viewOptions.search = '';
    viewOptions.favorites = false;
    repaint();
    pad = padOf(itemId);
  }
  if (pad) {
    mediaDetail.openDetail(pad);
  }
}

// Leaving the tab closes the window, which lives outside it (the router calls
// this, like the board's own `closeDetail`).
export function closeSoundboardDetail() {
  mediaDetail.closeDetail();
}

// The open window follows the soundboard: its information column is rebuilt
// from the sound's current state, and it closes when the sound is gone (its
// media left the board, another guild).
function syncDetail() {
  const itemId = mediaDetail.openId();
  if (!itemId) {
    return;
  }
  if (!entryOf(itemId)) {
    mediaDetail.closeDetail();
    return;
  }
  mediaDetail.refreshDetail();
}

function padOf(itemId) {
  return Array.from(document.querySelectorAll('.sb-pad')).find((node) => node.dataset.itemId === itemId) || null;
}

function artworkOf(entry) {
  const artwork = entry.item && entry.item.artwork;
  return artwork && artwork.url ? artwork.url : null;
}

function kindGlyph(entry) {
  return icon(entry.item && entry.item.kind === 'video' ? 'video' : 'audio');
}

// A signed media link is good for an hour: an expired one would only fail, so
// the window then shows the sound without a player.
function playableUrl(item) {
  const url = typeof item.mediaUrl === 'string' ? item.mediaUrl : '';
  const expiresAt = Number(item.mediaUrlExpiresAt);
  return expiresAt > 0 && expiresAt <= Date.now() ? '' : url;
}

// What views/media-detail.js needs to know about a sound: its media, listened
// to at its own level (the window's player caps it at full volume), and the
// two nodes this view builds.
function describeSound(itemId) {
  const entry = entryOf(itemId);
  if (!entry) {
    return null;
  }
  const item = entry.item || {};
  const access = store.access();
  const shape = item.artwork;
  const width = Number(shape && shape.width);
  const height = Number(shape && shape.height);
  return {
    kind: item.kind === 'video' ? 'video' : 'audio',
    url: playableUrl(item),
    expiresAt: item.mediaUrlExpiresAt,
    poster: artworkOf(entry) || '',
    ratio: width > 0 && height > 0 ? width / height : null,
    volume: entry.volume / VOLUME_DEFAULT,
    label: titleOf(entry),
    detailBody: () => soundDetail(entry, access),
    // The favorite toggle sits in the top bar, like the board's.
    tools: () => favoriteTool(entry, access),
  };
}

function favoriteTool(entry, access) {
  if (access !== 'full') {
    return null;
  }
  const favorite = Boolean(entry.item && entry.item.favorite);
  return h(
    'button',
    {
      type: 'button',
      class: `btn is-quiet fav-toggle hp-fav${favorite ? ' is-on' : ''}`,
      'data-focus-key': 'favorite',
      'aria-pressed': String(favorite),
      title: favorite ? 'Retirer des favoris' : 'Ajouter aux favoris',
      onClick: () => store.toggleFavorite(entry.itemId).then((result) => show(result)),
    },
    h('span', { class: 'hp-fav-glyph' }, icon('star')),
    h('span', { class: 'hp-fav-label' }, favorite ? 'Retirer des favoris' : 'Ajouter aux favoris'),
  );
}

function moveButtons(entry) {
  const up = stepEntry(store.soundboard, entry.itemId, -1);
  const down = stepEntry(store.soundboard, entry.itemId, 1);
  const move = (target) => store.moveEntry(entry.itemId, target).then((result) => show(result));
  return h(
    'div',
    { class: 'sb-move' },
    h('button', { class: 'btn is-quiet', type: 'button', 'data-focus-key': 'move-up', disabled: !up, onClick: () => move(up) }, icon('up'), 'Monter'),
    h('button', { class: 'btn is-quiet', type: 'button', 'data-focus-key': 'move-down', disabled: !down, onClick: () => move(down) }, icon('down'), 'Descendre'),
  );
}

// The information column of the window: the name, the settings as the board's
// fact rows, and the actions pinned at its foot. Every change applies at once.
function soundDetail(entry, access) {
  const editable = access === 'full';
  const title = titleOf(entry);
  const volumeValue = h('span', { class: 'sb-volume-value' }, formatVolume(entry.volume));
  const volume = h('input', {
    class: 'sb-volume',
    'data-focus-key': 'volume',
    type: 'range',
    min: String(VOLUME_MIN),
    max: String(VOLUME_MAX),
    step: '5',
    value: String(entry.volume),
    disabled: !editable,
    'aria-label': `Volume de ${title}`,
    onInput: (event) => {
      volumeValue.textContent = formatVolume(event.target.value);
    },
    onChange: (event) => store.setVolume(entry.itemId, Number(event.target.value)).then((result) => show(result)),
  });
  bindRangeFill(volume);
  if (editable) {
    resetOnDoubleClick(volume, VOLUME_DEFAULT);
  }
  const category = h(
    'select',
    {
      class: 'field sb-category',
      'data-focus-key': 'category',
      disabled: !editable,
      'aria-label': 'Catégorie',
      onChange: (event) =>
        store.moveEntry(entry.itemId, { categoryId: event.target.value || null, beforeItemId: null }).then((result) => show(result)),
    },
    h('option', { value: '', selected: !entry.categoryId }, UNSORTED_LABEL),
    store.soundboard.categories.map((value) => h('option', { value: value.id, selected: value.id === entry.categoryId }, value.name)),
  );
  category.value = entry.categoryId || '';
  const kicker = [entry.item && entry.item.kind === 'video' ? 'Son d’une vidéo' : 'Audio', formatDuration(entry.item && entry.item.durationSec)]
    .filter(Boolean)
    .join(' · ');
  const facts = [
    h('dt', null, 'Volume'),
    h('dd', null, h('div', { class: 'sb-volume-row' }, volume, volumeValue)),
    h('dt', null, 'Raccourci'),
    h(
      'dd',
      null,
      shortcutField({
        kind: 'item',
        id: entry.itemId,
        accelerator: entry.accelerator,
        lost: conflictFor(store.conflicts, { itemId: entry.itemId }),
        editable,
      }),
    ),
    h('dt', null, 'Catégorie'),
    h('dd', null, category),
  ];
  return h(
    'div',
    null,
    h('div', { class: 'hp-page-head' }, h('p', { class: 'hp-page-kicker', title: kicker }, kicker), h('h2', { class: 'hp-page-title', title }, title)),
    h(
      'div',
      { class: 'hp-page-footer' },
      h('dl', { class: 'hp-page-facts sb-facts' }, facts),
      h(
        'div',
        { class: 'hp-page-actionzone' },
        h(
          'div',
          { class: 'hp-page-actions' },
          h('button', { class: 'btn is-air is-wide hp-page-send', type: 'button', onClick: () => playSound(entry) }, icon('play'), 'Jouer dans le micro'),
        ),
        editable
          ? h(
              'div',
              { class: 'hp-page-secondary' },
              moveButtons(entry),
              entry.categoryId
                ? h(
                    'button',
                    { class: 'btn is-quiet sb-reset', type: 'button', onClick: () => resetCategory(entry, title) },
                    icon('replay'),
                    resetLabel(),
                  )
                : null,
            )
          : h('p', { class: 'hint' }, 'Session en lecture seule : les réglages ne peuvent pas changer sur cet appareil.'),
      ),
    ),
  );
}

// --- back to the default section ---

// A sound never leaves the soundboard: every board media with a sound is in
// it. What can be undone is its category, which puts it back in the default
// section, the one that holds the sounds sorted into none.
function resetLabel() {
  return `Remettre dans « ${UNSORTED_LABEL} »`;
}

function resetCategory(entry, title) {
  return store.moveEntry(entry.itemId, { categoryId: null }).then((result) => show(result, `« ${title} » remis dans « ${UNSORTED_LABEL} ».`));
}

// --- drag and drop ---

function dropSide(event, node, vertical = false) {
  const rect = node.getBoundingClientRect();
  return vertical ? event.clientY < rect.top + rect.height / 2 : event.clientX < rect.left + rect.width / 2;
}

function clearDropMarks() {
  for (const node of document.querySelectorAll('.is-drop-before, .is-drop-after, .is-drop-into')) {
    node.classList.remove('is-drop-before', 'is-drop-after', 'is-drop-into');
  }
}

function draggedEntryId(event) {
  const fromData = event.dataTransfer && typeof event.dataTransfer.getData === 'function' ? event.dataTransfer.getData(DROP_TYPE) : '';
  return fromData || (dragging && dragging.kind === 'entry' ? dragging.id : null);
}

function startDrag(event, kind, id) {
  dragging = { kind, id };
  if (event.dataTransfer) {
    event.dataTransfer.effectAllowed = 'move';
    if (kind === 'entry') {
      event.dataTransfer.setData(DROP_TYPE, id);
    }
    event.dataTransfer.setData('text/plain', '');
  }
  event.currentTarget.classList.add('is-dragging');
}

function endDrag(event) {
  dragging = null;
  event.currentTarget.classList.remove('is-dragging');
  clearDropMarks();
}

function allowDrop(event, kind) {
  if (!dragging || dragging.kind !== kind) {
    return false;
  }
  event.preventDefault();
  if (event.dataTransfer) {
    event.dataTransfer.dropEffect = 'move';
  }
  return true;
}

// A pad's drop target: before it (left half) or before the next pad of its
// section (right half).
function padDropHandlers(entry, sectionEntries, categoryId) {
  return {
    onDragover: (event) => {
      if (!allowDrop(event, 'entry')) {
        return;
      }
      event.stopPropagation();
      const before = dropSide(event, event.currentTarget);
      clearDropMarks();
      event.currentTarget.classList.add(before ? 'is-drop-before' : 'is-drop-after');
    },
    onDrop: (event) => {
      const itemId = draggedEntryId(event);
      if (!itemId) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      clearDropMarks();
      // Before the dragged sound itself is no move: the model refuses it.
      const next = sectionEntries[sectionEntries.findIndex((value) => value.itemId === entry.itemId) + 1];
      const beforeItemId = dropSide(event, event.currentTarget) ? entry.itemId : next ? next.itemId : null;
      dragging = null;
      store.moveEntry(itemId, { categoryId, beforeItemId }).then((result) => show(result));
    },
  };
}

// A section's empty space takes a sound at its end, and a category header
// takes another category before or after it.
function sectionDropHandlers(categoryId) {
  return {
    onDragover: (event) => {
      if (allowDrop(event, 'entry')) {
        clearDropMarks();
        event.currentTarget.classList.add('is-drop-into');
      }
    },
    onDragleave: (event) => event.currentTarget.classList.remove('is-drop-into'),
    onDrop: (event) => {
      const itemId = draggedEntryId(event);
      if (!itemId) {
        return;
      }
      event.preventDefault();
      clearDropMarks();
      dragging = null;
      store.moveEntry(itemId, { categoryId, beforeItemId: null }).then((result) => show(result));
    },
  };
}

function categoryDropHandlers(categoryId) {
  return {
    onDragover: (event) => {
      if (allowDrop(event, 'category')) {
        clearDropMarks();
        event.currentTarget.classList.add(dropSide(event, event.currentTarget, true) ? 'is-drop-before' : 'is-drop-after');
      }
    },
    onDrop: (event) => {
      if (!dragging || dragging.kind !== 'category') {
        return;
      }
      event.preventDefault();
      clearDropMarks();
      const moving = dragging.id;
      dragging = null;
      // Before the dragged category itself is no move: the model refuses it.
      const { categories } = store.soundboard;
      const next = categories[categories.findIndex((value) => value.id === categoryId) + 1];
      const before = dropSide(event, event.currentTarget, true) ? categoryId : next ? next.id : null;
      store.moveCategory(moving, before).then((result) => show(result));
    },
  };
}

// --- pads and sections ---

function openPadMenu(event, entry, access) {
  const editable = access === 'full';
  openContextMenu(event, [
    { heading: titleOf(entry) },
    { label: 'Jouer dans le micro', icon: 'play', onSelect: () => playSound(entry) },
    { label: 'Réglages du son', icon: 'settings', onSelect: () => openSoundDetail(entry.itemId) },
    editable
      ? { label: entry.item && entry.item.favorite ? 'Retirer des favoris' : 'Ajouter aux favoris', icon: 'star', onSelect: () => store.toggleFavorite(entry.itemId).then((result) => show(result)) }
      : null,
    editable && entry.categoryId ? 'separator' : null,
    editable && entry.categoryId
      ? { label: resetLabel(), icon: 'replay', onSelect: () => resetCategory(entry, titleOf(entry)) }
      : null,
  ]);
}

function padNode(entry, { draggable, access, sectionEntries, categoryId }) {
  const title = titleOf(entry);
  const art = artworkOf(entry);
  const lost = entry.accelerator ? conflictFor(store.conflicts, { itemId: entry.itemId }) : null;
  const duration = formatDuration(entry.item && entry.item.durationSec);
  const node = h(
    'div',
    {
      class: 'sb-pad',
      'data-item-id': entry.itemId,
      draggable: draggable ? 'true' : null,
      onDragstart: draggable ? (event) => startDrag(event, 'entry', entry.itemId) : null,
      onDragend: draggable ? endDrag : null,
      onContextmenu: (event) => openPadMenu(event, entry, access),
      ...(draggable ? padDropHandlers(entry, sectionEntries, categoryId) : {}),
    },
    h(
      'button',
      {
        class: 'sb-pad-play',
        type: 'button',
        'aria-label': `Jouer ${title}`,
        title: lost ? `${title} : ${lostReason(lost)}` : title,
        onClick: () => playSound(entry),
      },
      h('span', { class: `sb-pad-art${art ? ' has-art' : ''}` }, art ? h('img', { src: art, alt: '', loading: 'lazy', draggable: 'false' }) : kindGlyph(entry)),
      h(
        'span',
        { class: 'sb-pad-text' },
        h('span', { class: 'sb-pad-title' }, title),
        h(
          'span',
          { class: 'sb-pad-meta' },
          duration ? h('span', null, duration) : null,
          entry.volume !== VOLUME_DEFAULT ? h('span', { class: 'sb-pad-volume' }, formatVolume(entry.volume)) : null,
        ),
      ),
    ),
    entry.item && entry.item.favorite ? h('span', { class: 'sb-pad-fav', title: 'Favori du board' }, icon('star')) : null,
    entry.accelerator
      ? h(
          'span',
          { class: `sb-pad-key${lost ? ' is-lost' : ''}`, title: lost ? lostReason(lost) : 'Raccourci global' },
          lost ? icon('warning') : null,
          h('kbd', null, shortcutLabel(entry.accelerator)),
        )
      : null,
    h(
      'button',
      {
        class: 'sb-pad-more',
        type: 'button',
        title: 'Réglages du son',
        'aria-label': `Réglages de ${title}`,
        onClick: () => openSoundDetail(entry.itemId),
      },
      icon('settings'),
    ),
    h('span', { class: 'sb-pad-progress', 'aria-hidden': 'true' }, h('span', { class: 'sb-pad-progress-fill' })),
  );
  syncPad(node);
  return node;
}

function promptCategoryName({ title, actionLabel, initial = '', onSubmit }) {
  openDialog((close) => {
    const input = h('input', { class: 'field', type: 'text', value: initial, maxlength: '64', 'data-autofocus': '', 'aria-label': 'Nom de la catégorie' });
    const submit = async (event) => {
      event.preventDefault();
      const result = await onSubmit(input.value);
      if (result.ok) {
        close();
      } else {
        show(result);
      }
    };
    return [
      h('h2', null, title),
      h(
        'form',
        { class: 'sb-category-form', onSubmit: submit },
        h('label', { class: 'sb-field-label' }, 'Nom', input),
        h(
          'div',
          { class: 'actions' },
          h('button', { class: 'btn is-quiet', type: 'button', onClick: close }, 'Annuler'),
          h('button', { class: 'btn is-primary', type: 'submit' }, actionLabel),
        ),
      ),
    ];
  });
}

function openCategoryMenu(event, category) {
  const up = stepCategory(store.soundboard, category.id, -1);
  const down = stepCategory(store.soundboard, category.id, 1);
  const move = (target) => store.moveCategory(category.id, target.beforeCategoryId).then((result) => show(result));
  openContextMenu(event, [
    { heading: category.name },
    {
      label: 'Renommer…',
      icon: 'edit',
      onSelect: () =>
        promptCategoryName({
          title: 'Renommer la catégorie',
          actionLabel: 'Renommer',
          initial: category.name,
          onSubmit: (name) => store.renameCategory(category.id, name),
        }),
    },
    {
      label: category.randomAccelerator ? 'Changer le raccourci aléatoire' : 'Définir un raccourci aléatoire',
      icon: 'shuffle',
      onSelect: () => startCapture('category', category.id),
    },
    category.randomAccelerator
      ? { label: 'Retirer le raccourci aléatoire', icon: 'close', onSelect: () => saveCapturedShortcut({ kind: 'category', id: category.id }, null, null) }
      : null,
    up ? { label: 'Monter', icon: 'up', onSelect: () => move(up) } : null,
    down ? { label: 'Descendre', icon: 'down', onSelect: () => move(down) } : null,
    'separator',
    {
      label: 'Supprimer…',
      icon: 'remove',
      danger: true,
      onSelect: () =>
        confirmDialog(
          `Supprimer « ${category.name} » ?`,
          'Ses sons restent dans ta soundboard, sans catégorie.',
          'Supprimer',
          () => store.deleteCategory(category.id).then((result) => show(result)),
        ),
    },
  ]);
}

function categoryKey(category, editable) {
  const lost = conflictFor(store.conflicts, { categoryId: category.id });
  if (isCapturing('category', category.id)) {
    return shortcutField({ kind: 'category', id: category.id, accelerator: category.randomAccelerator, lost, editable });
  }
  if (!category.randomAccelerator) {
    return null;
  }
  return h(
    'span',
    { class: `sb-pad-key sb-section-key${lost ? ' is-lost' : ''}`, title: lost ? lostReason(lost) : 'Raccourci du son aléatoire de cette catégorie' },
    lost ? icon('warning') : null,
    h('kbd', null, shortcutLabel(category.randomAccelerator)),
  );
}

function sectionNode(section, { access, draggable }) {
  const editable = access === 'full';
  const category = section.category;
  const name = category ? category.name : UNSORTED_LABEL;
  const head = h(
    'header',
    {
      class: 'sb-section-head',
      // A category is dragged by its header; the unsorted sounds are none.
      ...(draggable && category
        ? {
            draggable: 'true',
            onDragstart: (event) => startDrag(event, 'category', category.id),
            onDragend: endDrag,
            ...categoryDropHandlers(category.id),
          }
        : {}),
    },
    h('h2', { class: 'sb-section-title' }, name),
    h('span', { class: 'sb-section-count' }, String(section.entries.length)),
    category ? categoryKey(category, editable) : null,
    h('span', { class: 'sb-section-spacer' }),
    section.entries.length > 0
      ? h(
          'button',
          {
            class: 'btn is-quiet sb-random',
            type: 'button',
            title: `Jouer un son au hasard de « ${name} »`,
            onClick: () => store.random(section.id).then((result) => show(result)),
          },
          icon('shuffle'),
          'Aléatoire',
        )
      : null,
    category && editable
      ? h(
          'button',
          {
            class: 'btn is-quiet icon-btn sb-section-more',
            type: 'button',
            title: 'Gérer la catégorie',
            'aria-label': `Gérer la catégorie ${name}`,
            onClick: (event) => openCategoryMenu(event, category),
          },
          icon('menu'),
        )
      : null,
  );
  const drop = draggable ? sectionDropHandlers(section.id) : {};
  const body =
    section.entries.length > 0
      ? h(
          'div',
          { class: 'sb-grid', ...drop },
          section.entries.map((entry) => padNode(entry, { draggable, access, sectionEntries: section.entries, categoryId: section.id })),
        )
      : h('div', { class: 'sb-section-empty', ...drop }, draggable ? 'Glisse un son ici.' : 'Aucun son dans cette catégorie.');
  return h('section', { class: 'sb-section', 'data-category-id': section.id || '' }, head, body);
}

function buildContent(access) {
  const shown = sections(store.soundboard, viewOptions);
  const draggable = canReorder(viewOptions, access);
  if (store.soundboard.entries.length === 0 && store.soundboard.categories.length === 0) {
    return [
      h(
        'div',
        { class: 'empty sb-empty' },
        h('h2', null, 'Ta soundboard est vide'),
        h('p', null, 'Elle reprend les audios du board et la piste son de ses vidéos : aucun média de la guilde n’en a pour l’instant. Dès qu’il y en a un, il apparaît ici, prêt à être joué dans ton micro ou avec un raccourci.'),
      ),
    ];
  }
  if (shown.length === 0) {
    return [
      h(
        'div',
        { class: 'empty' },
        h('h2', null, 'Aucun son trouvé'),
        h('p', null, 'Aucun son ne correspond à cette recherche ou à ce filtre.'),
        h(
          'button',
          {
            class: 'btn',
            type: 'button',
            onClick: () => {
              viewOptions.search = '';
              viewOptions.favorites = false;
              repaint();
            },
          },
          'Tout afficher',
        ),
      ),
    ];
  }
  return shown.map((section) => sectionNode(section, { access, draggable }));
}

// Filtering repaints the sounds only: the search field keeps its focus and
// its caret while typing.
function refreshContent() {
  document.querySelector('.sb-body').replaceChildren(...buildContent(store.access()));
}

// --- toolbar and states ---

function toolbar(access) {
  const favorites = h(
    'button',
    {
      class: `chip sb-favorites${viewOptions.favorites ? ' is-active' : ''}`,
      type: 'button',
      'aria-pressed': String(viewOptions.favorites),
      onClick: (event) => {
        viewOptions.favorites = !viewOptions.favorites;
        event.currentTarget.classList.toggle('is-active', viewOptions.favorites);
        event.currentTarget.setAttribute('aria-pressed', String(viewOptions.favorites));
        refreshContent();
      },
    },
    icon('star'),
    'Favoris',
  );
  const sort = h(
    'select',
    {
      class: 'field sb-sort',
      'aria-label': 'Trier les sons',
      onChange: (event) => {
        viewOptions.sort = event.target.value;
        refreshContent();
      },
    },
    Object.entries(SORT_LABELS).map(([value, label]) => h('option', { value }, label)),
  );
  sort.value = viewOptions.sort;
  return h(
    'div',
    { class: 'sb-toolbar' },
    h('input', {
      class: 'field sb-search',
      'data-focus-key': 'search',
      type: 'search',
      placeholder: 'Rechercher',
      'aria-label': 'Rechercher un son',
      value: viewOptions.search,
      onInput: (event) => {
        viewOptions.search = event.target.value;
        refreshContent();
      },
    }),
    favorites,
    h('label', { class: 'sb-sort-label' }, h('span', null, 'Trier'), sort),
    h('span', { class: 'sb-toolbar-spacer' }),
    access === 'full'
      ? h(
          'button',
          {
            class: 'btn is-quiet sb-new-category',
            type: 'button',
            onClick: () =>
              promptCategoryName({ title: 'Nouvelle catégorie', actionLabel: 'Créer', onSubmit: (name) => store.createCategory(name) }),
          },
          icon('plus'),
          'Catégorie',
        )
      : null,
  );
}

// The state line under the toolbar: lost shortcuts, the sounds the server
// still prepares or that cannot play, how sounds mix, and how full the
// soundboard is.
function statusLine() {
  const lostCount = store.lostCount();
  const { entries } = store.soundboard;
  return h(
    'div',
    { class: 'sb-status' },
    lostCount > 0
      ? h(
          'button',
          { class: 'btn is-quiet sb-lost', type: 'button', onClick: openLostDialog },
          icon('warning'),
          lostCount > 1 ? `${lostCount} raccourcis inactifs` : '1 raccourci inactif',
        )
      : null,
    h('span', { class: 'sb-count', title: 'Médias du board qui ont un son' }, `${entries.length} ${entries.length > 1 ? 'sons' : 'son'}`),
    h('span', { class: 'sb-cache', role: 'status' }, cacheText()),
    h('span', { class: 'sb-toolbar-spacer' }),
    h('span', { class: 'sb-mode' }, modeLabel(transportState(store.playback).mode)),
  );
}

function skeleton() {
  return h(
    'div',
    { class: 'sb-grid sb-skeleton', role: 'status', 'aria-busy': 'true' },
    h('span', { class: 'sr-only' }, 'Chargement de la soundboard…'),
    Array.from({ length: 8 }, () => h('div', { class: 'sb-pad is-skeleton', 'aria-hidden': 'true' }, h('span', { class: 'skeleton-block' }))),
  );
}

function retry() {
  store.load(state.activeGuildId);
  repaint();
}

export function renderSoundboard() {
  const context = soundboardContext();
  if (context.guildId && realtimeGuildId !== context.guildId) {
    realtimeGuildId = context.guildId;
    store.refreshRealtime();
  }
  store.ensureLoaded();
  const access = store.access();
  if (access === 'unavailable') {
    return h(
      'div',
      { class: 'empty sb-unavailable' },
      h('h2', null, 'Soundboard réservée aux membres'),
      store.errorCode === 'forbidden' ? h('p', null, unavailableMessage(store.errorCode)) : null,
      h('p', null, 'Elle réunit les médias du board qui ont un son, que les membres jouent dans leur micro. Un admin de la guilde peut te passer membre.'),
    );
  }
  if (!store.loaded) {
    if (store.error && !store.loading) {
      return h(
        'div',
        { class: 'empty' },
        h('h2', null, 'Soundboard indisponible'),
        h('p', null, store.error),
        h('button', { class: 'btn is-primary', type: 'button', onClick: retry }, 'Réessayer'),
      );
    }
    return h('div', { class: 'soundboard' }, skeleton());
  }
  return h(
    'div',
    { class: 'soundboard' },
    h('div', { class: 'sb-head' }, transportBar(), toolbar(access), statusLine()),
    micBannerNode(),
    access === 'readonly'
      ? h('div', { class: 'board-banner sb-readonly', role: 'status' }, 'Session en lecture seule : tu peux jouer tes sons, pas modifier la soundboard depuis cet appareil.')
      : null,
    store.error
      ? h(
          'div',
          { class: 'board-banner is-stale', role: 'status' },
          h('span', null, 'Impossible d’actualiser la soundboard.'),
          h('button', { class: 'btn is-quiet', type: 'button', onClick: retry }, 'Réessayer'),
        )
      : null,
    h('div', { class: 'sb-body' }, buildContent(access)),
  );
}
