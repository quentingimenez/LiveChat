// Background uploads: link submissions, chunked file uploads and their
// provisional cards on the board.
//
// An upload never blocks the dialog: it is added to `state.uploads`, rendered
// as a provisional card, and handled in the background. At most
// MAX_ACTIVE_UPLOADS requests run at once; once the server accepts a media the
// entry switches to `converting`, which frees its slot.

import { openContextMenu } from '../core/contextmenu.js';
import { h, icon, registerIcons } from '../core/dom.js';
import { invoke, listen } from '../core/ipc.js';
import { ERROR_LABELS, state } from '../core/state.js';
import { notify } from '../core/toast.js';
import {
  chunkRanges,
  defaultTitle,
  ingestionErrorMessage,
  linkUploadBody,
  uploadErrorMessage,
  uploadStatusLabel,
} from '../core/upload-helpers.js';
import { requestItemsReload } from '../data.js';

const CHUNK_SIZE = 4 * 1024 * 1024;
const MAX_ACTIVE_UPLOADS = 3;
const MAX_PENDING_INGESTIONS = 50;
const RESYNC_INTERVAL_MS = 15000;
let nextUploadId = 1;
// Results received before their 202 response registered the ingestionId.
const pendingIngestions = new Map();
// Guilds whose ingestion list is currently being read.
const resyncingGuilds = new Set();
let resyncTimer = null;

// No link glyph exists in core/dom.js: add one from this feature module.
registerIcons({
  link: 'M10.6 13.4a4 4 0 005.6 0l2.4-2.4a4 4 0 00-5.7-5.7l-1.3 1.3M13.4 10.6a4 4 0 00-5.6 0l-2.4 2.4a4 4 0 005.7 5.7l1.3-1.3',
});

function uploadsChanged(entry) {
  syncResyncFallback();
  document.dispatchEvent(new CustomEvent('livechat:uploads', { detail: entry ? { id: entry.id } : null }));
}

function findUpload(id) {
  return state.uploads.find((entry) => entry.id === id) || null;
}

function findUploadByIngestion(ingestionId) {
  return state.uploads.find((entry) => entry.ingestionId === ingestionId) || null;
}

function isLive(entry) {
  return state.uploads.includes(entry);
}

function convertingEntriesForGuild(guildId) {
  return state.uploads.filter(
    (entry) => entry.guildId === guildId && entry.status === 'converting' && !entry.cancelled,
  );
}

function rejectionMessage(error) {
  if (typeof error === 'string') {
    return error;
  }
  return (error && error.message) || 'L’envoi a échoué.';
}

function uploadTitle(entry) {
  if (entry.title) {
    return entry.title;
  }
  if (entry.kind === 'link') {
    try {
      return new URL(entry.url).hostname.replace(/^www\./, '');
    } catch {
      return entry.url || 'Lien';
    }
  }
  return defaultTitle(entry.label) || 'Fichier';
}

function newId() {
  const id = `upload-${Date.now()}-${nextUploadId}`;
  nextUploadId += 1;
  return id;
}

export function uploadsForGuild(guildId) {
  return state.uploads.filter((entry) => entry.guildId === guildId);
}

// `playOnce: true` sends the link to the overlays without adding it to the
// board: the provisional card disappears once the playback job is created.
// `displayDurationSec` is the display time of that play, for an image only.
// `forceRefresh` asks the server to download the link again even when it
// already has the media, instead of reusing its cached copy.
// `refreshItemId` marks an ingestion started from an existing card: the server
// updates that card's media in place and answers `created: false`.
export function startLinkUpload({
  guildId,
  url,
  title = '',
  message = '',
  playOnce = false,
  displayDurationSec = null,
  forceRefresh = false,
  refreshItemId = null,
}) {
  if (!guildId || !url) {
    return null;
  }
  const entry = {
    id: newId(),
    guildId,
    kind: 'link',
    label: url,
    url,
    title: String(title || '').trim(),
    // The text is the caption of a play-once; a board add keeps none.
    message: playOnce ? message || '' : '',
    // Likewise, a display time only belongs to a play-once.
    displayDurationSec: playOnce ? displayDurationSec ?? null : null,
    forceRefresh: Boolean(forceRefresh),
    refreshItemId: refreshItemId || null,
    playOnce: Boolean(playOnce),
    status: 'waiting',
    error: null,
    uploadId: null,
    ingestionId: null,
    retryable: true,
    cancelled: false,
  };
  state.uploads.push(entry);
  uploadsChanged(entry);
  pump();
  return entry;
}

// Refresh an existing link card from its source URL: the server re-downloads
// the media, replaces the cover and keeps the same item. Returns null when the
// item has no http source (an uploaded file, for instance).
export function startLinkRefresh({ guildId, item }) {
  const url = item && item.media && item.media.sourceUrl;
  if (!guildId || typeof url !== 'string' || !/^https?:\/\//i.test(url.trim())) {
    return null;
  }
  return startLinkUpload({
    guildId,
    url: url.trim(),
    title: item.title || '',
    forceRefresh: true,
    refreshItemId: item.id,
  });
}

// `replaceItemId`: the file replaces the media of that board item (an edited
// picture) instead of becoming a new item. `playOnce: true` sends it to the
// overlays without adding it to the board. `itemPatch` (board item fields, such
// as the display scale chosen in the image editor) is applied to the replaced
// item, or to the copy once it exists.
// `purpose: 'montage'` keeps the file temporary for a montage: `onResult`
// receives `{sourceId}` once that temporary source exists, and no board item is
// created.
export function startFileUpload({
  guildId,
  file,
  title = '',
  message = '',
  replaceItemId = null,
  playOnce = false,
  displayDurationSec = null,
  itemPatch = null,
  sha256 = null,
  forceRefresh = false,
  purpose = null,
  onResult = null,
}) {
  if (!guildId || !file) {
    return null;
  }
  const label = file.name || 'Fichier';
  const entry = {
    id: newId(),
    guildId,
    kind: 'file',
    label,
    file,
    title: String(title || '').trim() || defaultTitle(label),
    // The text is the caption of a play-once; a board add keeps none.
    message: playOnce ? message || '' : '',
    // Likewise, a display time only belongs to a play-once.
    displayDurationSec: playOnce ? displayDurationSec ?? null : null,
    replaceItemId: replaceItemId || null,
    itemPatch: itemPatch && Object.keys(itemPatch).length ? itemPatch : null,
    // The digest lets the server import an already cached upload without
    // receiving its bytes. `forceRefresh` skips that shortcut.
    sha256: sha256 || null,
    forceRefresh: Boolean(forceRefresh),
    playOnce: Boolean(playOnce),
    purpose: purpose || null,
    status: 'waiting',
    error: null,
    uploadId: null,
    ingestionId: null,
    retryable: true,
    cancelled: false,
    // Called once the temporary montage source exists, with `{sourceId}`.
    onResult: typeof onResult === 'function' ? onResult : null,
  };
  state.uploads.push(entry);
  uploadsChanged(entry);
  pump();
  return entry;
}

// An audio or a video edited on the board: the server applies `recipe` to the
// media of `itemId`, then adds the result (`replace: false`) or puts it in
// place of the original. `mediaKind` is the kind of the result, `itemPatch`
// the board item fields chosen in the editor (the display scale).
export function startEditJob({
  guildId,
  itemId,
  title = '',
  recipe,
  replace = false,
  mediaKind = 'video',
  itemPatch = null,
}) {
  if (!guildId || !itemId || !recipe) {
    return null;
  }
  const entry = {
    id: newId(),
    guildId,
    kind: 'edit',
    label: title || 'Montage',
    itemId,
    recipe,
    replace: Boolean(replace),
    mediaKind,
    title: String(title || '').trim(),
    message: '',
    itemPatch: itemPatch && Object.keys(itemPatch).length ? itemPatch : null,
    replaceItemId: replace ? itemId : null,
    playOnce: false,
    status: 'waiting',
    error: null,
    uploadId: null,
    ingestionId: null,
    retryable: true,
    cancelled: false,
  };
  state.uploads.push(entry);
  uploadsChanged(entry);
  pump();
  return entry;
}

// Temporary file ids of a compose payload, without the `upload:` prefix. The
// server keeps them when a render fails so the entry can be retried; removing
// that failed entry must free them.
function composeUploadSourceIds(sources) {
  return sources
    .filter((itemId) => typeof itemId === 'string' && itemId.startsWith('upload:'))
    .map((itemId) => itemId.slice('upload:'.length));
}

// Queue entry of a montage render. `submitCompose` builds the same one, already
// tracked for its ingestion: a failed render must retry with the same body.
function composeEntry({ guildId, title = '', sources, recipe, mediaKind = 'video' }) {
  return {
    id: newId(),
    guildId,
    kind: 'compose',
    label: title || 'Montage',
    sources,
    uploadSourceIds: composeUploadSourceIds(sources),
    recipe,
    mediaKind,
    title: String(title || '').trim(),
    message: '',
    itemPatch: null,
    replaceItemId: null,
    playOnce: false,
    status: 'waiting',
    error: null,
    uploadId: null,
    ingestionId: null,
    retryable: true,
    cancelled: false,
  };
}

// Sends a montage compose request from the editor, before it closes, so a
// refused recipe leaves the montage editable and the sources alive. On 202 the
// upload joins the queue already in its `converting` state: the provisional
// card shows the conversion, and a failed render is retried from the board
// (the server now keeps the sources of a failed compose).
export async function submitCompose({ guildId, title = '', sources, recipe, mediaKind = 'video' }) {
  if (!guildId || !Array.isArray(sources) || sources.length === 0 || !recipe) {
    return { ok: false, message: 'Le montage est vide.' };
  }
  let response;
  try {
    response = await invoke('guild_api', {
      payload: {
        guildId,
        method: 'POST',
        path: '/overlay/media-board/compose',
        body: {
          title: String(title || '').trim(),
          sources,
          recipe,
        },
      },
    });
  } catch (error) {
    return { ok: false, message: rejectionMessage(error) };
  }
  if (!response || !response.ok || response.status !== 202) {
    return { ok: false, message: composeErrorMessage(response) };
  }
  const ingestionId = response.body && response.body.ingestionId;
  if (typeof ingestionId !== 'string' || !ingestionId) {
    return { ok: false, message: 'Réponse inattendue du serveur.' };
  }
  const entry = composeEntry({ guildId, title, sources, recipe, mediaKind });
  state.uploads.push(entry);
  markConverting(entry, ingestionId);
  return { ok: true };
}

function deleteMontageSource(guildId, sourceId) {
  invoke('guild_api', {
    payload: {
      guildId,
      method: 'DELETE',
      path: `/overlay/media-board/montage-sources/${encodeURIComponent(sourceId)}`,
      body: null,
    },
  }).catch(() => {});
}

// A failed compose gives its temporary uploads back for a retry. Once the user
// removes that entry, no retry can use them: free each one. Only compose
// entries carry `uploadSourceIds`, and removeEntry runs once per entry (its
// index guard), so the status and the id list are enough.
function releaseFailedComposeSources(entry) {
  if (entry.status !== 'failed' || !entry.uploadSourceIds) {
    return;
  }
  for (const sourceId of entry.uploadSourceIds) {
    deleteMontageSource(entry.guildId, sourceId);
  }
}

function removeEntry(entry) {
  const index = state.uploads.indexOf(entry);
  if (index !== -1) {
    state.uploads.splice(index, 1);
    releaseFailedComposeSources(entry);
  }
  uploadsChanged(entry);
}

function fail(entry, message) {
  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  entry.status = 'failed';
  entry.error = message || 'L’envoi a échoué.';
  entry.uploadId = null;
  entry.ingestionId = null;
  uploadsChanged(entry);
}

function failIngestion(entry, error) {
  fail(entry, ingestionErrorMessage(error, ERROR_LABELS));
}

function rememberPendingIngestion(result) {
  pendingIngestions.set(result.ingestionId, result);
  while (pendingIngestions.size > MAX_PENDING_INGESTIONS) {
    const oldest = pendingIngestions.keys().next().value;
    pendingIngestions.delete(oldest);
  }
}

function takePendingIngestion(ingestionId) {
  const result = pendingIngestions.get(ingestionId);
  if (result) {
    pendingIngestions.delete(ingestionId);
  }
  return result || null;
}

function markConverting(entry, ingestionId) {
  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  entry.status = 'converting';
  entry.ingestionId = ingestionId;
  entry.uploadId = null;
  entry.error = null;
  uploadsChanged(entry);
  // A result may have arrived before the 202 response was handled.
  const pending = takePendingIngestion(ingestionId);
  if (pending) {
    applyIngestionResult(entry, pending);
  }
}

// Applies `itemPatch` to the item the upload created or replaced. The media
// itself is already saved: a failure only warns.
async function applyItemPatch(entry, itemId) {
  if (!entry.itemPatch) {
    return;
  }
  try {
    const response = await invoke('guild_api', {
      payload: {
        guildId: entry.guildId,
        method: 'PATCH',
        path: `/overlay/media-board/items/${encodeURIComponent(itemId)}`,
        body: entry.itemPatch,
      },
    });
    if (!response || !response.ok) {
      notify('Les réglages de la copie n’ont pas pu être enregistrés.', true);
    }
  } catch {
    notify('Les réglages de la copie n’ont pas pu être enregistrés.', true);
  }
}

async function finishIngestion(entry, result) {
  if (!isLive(entry) || entry.cancelled || entry.status !== 'converting' || entry.finishing) {
    return;
  }
  entry.finishing = true;
  const title = uploadTitle(entry);
  // A play-once never joins the board: the job it created is on its way to the
  // overlays, the provisional card goes away with a toast.
  if (entry.playOnce) {
    removeEntry(entry);
    notify(`« ${title} » envoyé aux overlays.`);
    return;
  }
  // An edit replacing its original creates nothing: the item changed media.
  if (entry.replaceItemId) {
    await applyItemPatch(entry, entry.replaceItemId);
    const done = () => {
      if (isLive(entry)) {
        removeEntry(entry);
        notify(`« ${title} » a été mis à jour.`);
      }
    };
    if (entry.guildId === state.activeGuildId) {
      requestItemsReload().then(done);
    } else {
      done();
    }
    return;
  }
  // A forced refresh of a card already on the board is not an add: the server
  // updated the media in place and returned the existing item. Reload it before
  // removing the provisional card, so the new file and cover appear.
  if (entry.forceRefresh && result.created === false) {
    const done = () => {
      if (!isLive(entry)) {
        return;
      }
      removeEntry(entry);
      notify(`« ${title} » rafraîchi depuis sa source.`);
    };
    if (entry.guildId === state.activeGuildId) {
      requestItemsReload().then(done);
    } else {
      done();
    }
    return;
  }
  if (result.created === false) {
    removeEntry(entry);
    notify(`« ${title} » est déjà sur le board.`);
    return;
  }
  // The copy starts with the settings chosen in the editor.
  if (result.itemId) {
    await applyItemPatch(entry, result.itemId);
  }
  // Another guild's board is not on screen: nothing to reload.
  if (entry.guildId !== state.activeGuildId) {
    removeEntry(entry);
    notify(`« ${title} » ajouté au board.`);
    return;
  }
  // Keep the provisional card until the real one is in the grid.
  requestItemsReload().then(() => {
    if (!isLive(entry)) {
      return;
    }
    removeEntry(entry);
    notify(`« ${title} » ajouté au board.`);
  });
}

function applyIngestionResult(entry, result) {
  if (!isLive(entry) || entry.cancelled || entry.status !== 'converting') {
    return;
  }
  if (!result || result.ok !== true) {
    const error = result && result.error;
    // The cached copy disappeared after the server accepted the digest. The
    // file is still here: send its bytes. Without the digest the server cannot
    // answer from its cache again, so this happens once.
    if (error && error.code === 'cache_miss' && entry.sha256) {
      entry.sha256 = null;
      requeue(entry);
      return;
    }
    failIngestion(entry, error);
    return;
  }
  void finishIngestion(entry, result).catch(() => {
    fail(entry, 'Le média n’a pas pu être ajouté au board.');
  });
}

function acceptIngestion(entry, response) {
  const ingestionId = response && response.body && response.body.ingestionId;
  if (typeof ingestionId !== 'string' || !ingestionId) {
    fail(entry, 'Réponse inattendue du serveur.');
    return;
  }
  markConverting(entry, ingestionId);
}

function handleMediaIngestion(result) {
  if (!result || typeof result.ingestionId !== 'string' || !result.ingestionId) {
    return;
  }
  const entry = findUploadByIngestion(result.ingestionId);
  if (entry) {
    applyIngestionResult(entry, result);
    return;
  }
  rememberPendingIngestion(result);
}

function guildIsConnected(guildId) {
  const guild = state.guilds.find(
    (candidate) => candidate && candidate.membership && candidate.membership.guildId === guildId,
  );
  return Boolean(guild && guild.connection && guild.connection.status === 'connected');
}

function guildsNeedingFallback() {
  const guilds = new Set();
  for (const entry of state.uploads) {
    if (entry.status === 'converting' && !entry.cancelled && !guildIsConnected(entry.guildId)) {
      guilds.add(entry.guildId);
    }
  }
  return [...guilds];
}

// While a guild has converting entries but no live WebSocket, poll its
// ingestion list. The timer stops as soon as no guild needs it.
function syncResyncFallback() {
  const guilds = guildsNeedingFallback();
  if (guilds.length === 0) {
    if (resyncTimer !== null) {
      clearInterval(resyncTimer);
      resyncTimer = null;
    }
    return;
  }
  if (resyncTimer !== null) {
    return;
  }
  resyncTimer = setInterval(() => {
    const targets = guildsNeedingFallback();
    if (targets.length === 0) {
      clearInterval(resyncTimer);
      resyncTimer = null;
      return;
    }
    for (const guildId of targets) {
      resyncGuild(guildId);
    }
  }, RESYNC_INTERVAL_MS);
}

async function resyncGuild(guildId) {
  const entries = convertingEntriesForGuild(guildId);
  if (entries.length === 0) {
    syncResyncFallback();
    return;
  }
  if (resyncingGuilds.has(guildId)) {
    return;
  }
  resyncingGuilds.add(guildId);
  // A file sent again meanwhile has an ingestion this answer may not know.
  const asked = new Map(entries.map((entry) => [entry, entry.ingestionId]));
  try {
    const response = await invoke('guild_api', {
      payload: {
        guildId,
        method: 'GET',
        path: '/overlay/media-board/ingestions',
      },
    });
    if (!response || !response.ok) {
      return;
    }
    const items = response.body && Array.isArray(response.body.items) ? response.body.items : [];
    const byId = new Map();
    for (const item of items) {
      if (item && typeof item.ingestionId === 'string') {
        byId.set(item.ingestionId, item);
      }
    }
    for (const entry of entries) {
      if (!isLive(entry) || entry.status !== 'converting' || entry.ingestionId !== asked.get(entry)) {
        continue;
      }
      const item = byId.get(entry.ingestionId);
      if (!item) {
        fail(entry, 'Le serveur a redémarré pendant la conversion.');
      } else if (item.status === 'ready') {
        applyIngestionResult(entry, {
          ingestionId: entry.ingestionId,
          ok: true,
          created: item.created,
          itemId: item.itemId,
          jobId: item.jobId,
        });
      } else if (item.status === 'failed') {
        applyIngestionResult(entry, {
          ingestionId: entry.ingestionId,
          ok: false,
          error: item.error,
        });
      }
    }
  } catch {
    // Transient read failure: the WebSocket result or the next poll finishes it.
  } finally {
    resyncingGuilds.delete(guildId);
    syncResyncFallback();
  }
}

export function initUploadIngestion() {
  listen('overlay://media-ingestion', handleMediaIngestion);
  document.addEventListener('livechat:guild-connected', (event) => {
    const guildId = event && event.detail ? event.detail.guildId : null;
    if (!guildId) {
      return;
    }
    syncResyncFallback();
    resyncGuild(guildId);
  });
  // A guild may also disconnect while an ingestion is converting: start the
  // fallback poll in that case.
  document.addEventListener('livechat:guilds-updated', syncResyncFallback);
}

function cancelRemote(uploadId) {
  return invoke('media_upload_cancel', { payload: { uploadId } }).catch(() => false);
}

// Starts waiting uploads while fewer than MAX_ACTIVE_UPLOADS are in flight.
function pump() {
  let slots = MAX_ACTIVE_UPLOADS - state.uploads.filter((entry) => entry.status === 'sending' && !entry.cancelled).length;
  for (const entry of state.uploads) {
    if (slots <= 0) {
      break;
    }
    if (entry.status !== 'waiting' || entry.cancelled) {
      continue;
    }
    entry.status = 'sending';
    entry.error = null;
    slots -= 1;
    uploadsChanged(entry);
    runUpload(entry);
  }
}

async function runUpload(entry) {
  try {
    if (entry.kind === 'link') {
      await sendLink(entry);
    } else if (entry.kind === 'edit') {
      await sendEdit(entry);
    } else if (entry.kind === 'compose') {
      await sendCompose(entry);
    } else {
      await sendFile(entry);
    }
  } catch (error) {
    fail(entry, rejectionMessage(error));
  } finally {
    pump();
  }
}

async function sendLink(entry) {
  let response;
  try {
    const body = linkUploadBody(entry);
    response = await invoke('guild_api', {
      payload: {
        guildId: entry.guildId,
        method: 'POST',
        path: '/overlay/media-board/items',
        body,
      },
    });
  } catch (error) {
    fail(entry, rejectionMessage(error));
    return;
  }
  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  if (!response || !response.ok) {
    fail(entry, uploadErrorMessage(response && response.status, response && response.body, ERROR_LABELS));
    return;
  }
  if (response.status !== 202) {
    fail(entry, uploadErrorMessage(response.status, response.body, ERROR_LABELS));
    return;
  }
  acceptIngestion(entry, response);
}

async function sendEdit(entry) {
  let response;
  try {
    response = await invoke('guild_api', {
      payload: {
        guildId: entry.guildId,
        method: 'POST',
        path: `/overlay/media-board/items/${encodeURIComponent(entry.itemId)}/edit`,
        body: { replace: entry.replace, title: entry.title, recipe: entry.recipe },
      },
    });
  } catch (error) {
    fail(entry, rejectionMessage(error));
    return;
  }
  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  if (!response || !response.ok || response.status !== 202) {
    const body = response && response.body;
    // The server explains a refused recipe in `message`.
    const detail = response && response.status === 400 && body && body.message ? `Montage refusé : ${body.message}` : null;
    fail(entry, detail || uploadErrorMessage(response && response.status, body, ERROR_LABELS));
    return;
  }
  acceptIngestion(entry, response);
}

// The queue and the editor share the compose failure wording: a 400 carries
// the server's explanation of the refused recipe.
function composeErrorMessage(response) {
  const body = response && response.body;
  const detail =
    response && response.status === 400 && body && body.message
      ? `Montage refusé : ${body.message}`
      : null;
  return detail || uploadErrorMessage(response && response.status, body, ERROR_LABELS);
}

async function sendCompose(entry) {
  let response;
  try {
    response = await invoke('guild_api', {
      payload: {
        guildId: entry.guildId,
        method: 'POST',
        path: '/overlay/media-board/compose',
        body: {
          title: entry.title,
          sources: entry.sources,
          recipe: entry.recipe,
        },
      },
    });
  } catch (error) {
    fail(entry, rejectionMessage(error));
    return;
  }
  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  if (!response || !response.ok || response.status !== 202) {
    fail(entry, composeErrorMessage(response));
    return;
  }
  acceptIngestion(entry, response);
}

async function sendFile(entry) {
  let started;
  try {
    started = await invoke('media_upload_start', {
      payload: {
        guildId: entry.guildId,
        filename: entry.label,
        title: entry.title,
        message: entry.playOnce ? entry.message : null,
        contentType: entry.file.type || null,
        size: entry.file.size,
        replaceItemId: entry.replaceItemId || null,
        playOnce: Boolean(entry.playOnce),
        displayDurationSec: entry.playOnce ? entry.displayDurationSec : null,
        sha256: entry.sha256 || null,
        forceRefresh: Boolean(entry.forceRefresh),
        purpose: entry.purpose || null,
      },
    });
  } catch (error) {
    fail(entry, rejectionMessage(error));
    return;
  }
  // The server found the bytes in its cache: it started the ingestion without
  // asking for a part. Nothing was uploaded, so there is no upload to cancel.
  if (started && typeof started.ingestionId === 'string' && started.ingestionId) {
    if (!isLive(entry) || entry.cancelled) {
      return;
    }
    markConverting(entry, started.ingestionId);
    return;
  }
  const uploadId = started && started.uploadId;
  if (!isLive(entry) || entry.cancelled) {
    if (uploadId) {
      cancelRemote(uploadId);
    }
    return;
  }
  if (!uploadId) {
    fail(entry, 'Le serveur n’a pas accepté l’envoi.');
    return;
  }
  entry.uploadId = uploadId;

  for (const [start, end] of chunkRanges(entry.file.size, CHUNK_SIZE)) {
    if (!isLive(entry) || entry.cancelled) {
      return;
    }
    let bytes;
    try {
      bytes = new Uint8Array(await entry.file.slice(start, end).arrayBuffer());
    } catch (error) {
      if (!isLive(entry) || entry.cancelled) {
        return;
      }
      await cancelRemote(uploadId);
      fail(entry, rejectionMessage(error));
      return;
    }
    if (!isLive(entry) || entry.cancelled) {
      return;
    }
    try {
      await invoke('media_upload_chunk', bytes, { headers: { 'x-upload-id': uploadId } });
    } catch (error) {
      if (!isLive(entry) || entry.cancelled) {
        return;
      }
      // The server already answered (e.g. file too large): stop sending and
      // collect its final response.
      if (rejectionMessage(error).includes('upload_closed')) {
        break;
      }
      await cancelRemote(uploadId);
      fail(entry, rejectionMessage(error));
      return;
    }
  }

  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  let result;
  try {
    result = await invoke('media_upload_finish', { payload: { uploadId } });
  } catch (error) {
    if (!isLive(entry) || entry.cancelled) {
      return;
    }
    await cancelRemote(uploadId);
    fail(entry, rejectionMessage(error));
    return;
  }
  if (!isLive(entry) || entry.cancelled) {
    return;
  }
  if (!result || !result.ok) {
    await cancelRemote(uploadId);
    fail(
      entry,
      uploadErrorMessage(result && result.status, result && result.body, ERROR_LABELS, {
        montage: entry.purpose === 'montage',
      }),
    );
    return;
  }
  // Un média de montage ne crée pas d’item : la réponse porte `sourceId` et le
  // callback du monteur le reçoit directement.
  if (entry.purpose === 'montage') {
    const sourceId = result.body && result.body.sourceId;
    if (result.status !== 201 || !sourceId) {
      fail(entry, uploadErrorMessage(result.status, result.body, ERROR_LABELS));
      return;
    }
    entry.status = 'done';
    uploadsChanged(entry);
    if (typeof entry.onResult === 'function') {
      try {
        entry.onResult({ sourceId });
      } catch {
        // Le média temporaire existe : le monteur décidera de son sort.
      }
    }
    removeEntry(entry);
    return;
  }
  if (result.status !== 202) {
    fail(entry, uploadErrorMessage(result.status, result.body, ERROR_LABELS));
    return;
  }
  acceptIngestion(entry, result);
}

export function retryUpload(id) {
  const entry = findUpload(id);
  if (!entry || entry.status !== 'failed' || entry.retryable === false) {
    return;
  }
  requeue(entry);
}

// Puts an entry back in the queue, as if it had just been added.
function requeue(entry) {
  entry.status = 'waiting';
  entry.error = null;
  entry.uploadId = null;
  entry.ingestionId = null;
  entry.cancelled = false;
  entry.finishing = false;
  uploadsChanged(entry);
  pump();
}

// Cancels an in-flight upload: the server is told, the entry disappears right
// away and the next waiting upload takes its slot.
export async function cancelUpload(id) {
  const entry = findUpload(id);
  if (!entry) {
    return;
  }
  entry.cancelled = true;
  const uploadId = entry.uploadId;
  const cancellation = uploadId ? cancelRemote(uploadId) : Promise.resolve(false);
  removeEntry(entry);
  pump();
  await cancellation;
}

export function removeUpload(id) {
  const entry = findUpload(id);
  if (!entry) {
    return;
  }
  entry.cancelled = true;
  removeEntry(entry);
  pump();
}

function uploadKind(entry) {
  if (entry.kind === 'link') {
    return 'link';
  }
  if (entry.kind === 'edit') {
    return entry.mediaKind;
  }
  if (entry.kind === 'compose') {
    return entry.mediaKind;
  }
  const type = (entry.file && entry.file.type) || '';
  if (type.startsWith('video/')) {
    return 'video';
  }
  if (type.startsWith('image/')) {
    return 'image';
  }
  if (type.startsWith('audio/')) {
    return 'audio';
  }
  return 'copy';
}

function uploadStateNode(entry) {
  if (entry.status === 'failed') {
    return h(
      'div',
      { class: 'upload-state is-failed', 'aria-live': 'polite' },
      h('p', { class: 'upload-error', title: entry.error }, entry.error || 'L’envoi a échoué.'),
      h(
        'div',
        { class: 'upload-actions' },
        entry.retryable === false
          ? null
          : h('button', { class: 'btn', type: 'button', onClick: () => retryUpload(entry.id) }, 'Réessayer'),
        h('button', { class: 'btn is-quiet', type: 'button', onClick: () => removeUpload(entry.id) }, 'Retirer'),
      ),
    );
  }
  let label = uploadStatusLabel(entry);
  return h('div', { class: 'upload-state', 'aria-live': 'polite' }, label);
}

// Same regular card anatomy as a normal card (framed surface, 16 / 10
// thumbnail, body) so the grid does not move when the provisional card is
// replaced by the real one.
export function renderUploadCard(entry) {
  const title = uploadTitle(entry);
  return h(
    'div',
    {
      class: 'card is-upload',
      'data-upload-id': entry.id,
      'data-guild-id': entry.guildId,
    },
    h(
      'div',
      { class: 'card-frame' },
      h(
        'div',
        { class: `thumb is-upload${entry.status === 'failed' ? ' is-failed' : ''}` },
        h('span', { class: 'glyph' }, icon(uploadKind(entry))),
        uploadStateNode(entry),
      ),
    ),
    h('div', { class: 'card-body' }, h('p', { class: 'card-title', title }, title)),
  );
}

export function openUploadMenu(event, entry) {
  openContextMenu(event, [
    { heading: uploadTitle(entry) },
    entry.status === 'failed' && entry.retryable !== false
      ? { label: 'Réessayer', icon: 'refresh', onSelect: () => retryUpload(entry.id) }
      : null,
    entry.status === 'waiting' || entry.status === 'sending'
      ? { label: 'Annuler l’envoi', icon: 'close', onSelect: () => { cancelUpload(entry.id); } }
      : null,
    entry.status === 'failed' ? { label: 'Retirer', icon: 'remove', danger: true, onSelect: () => removeUpload(entry.id) } : null,
  ]);
}
