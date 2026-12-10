// Media editor entry points: edit a media of the board (image, audio or
// video), retouch a local picture before it is sent, or mix local files (the
// tracks of a recording) into a new media.
//
// An edited picture is rendered here and sent like any file. An edited audio
// or video is described by a recipe the server applies. Either way the result
// becomes a new media of the board, or replaces the original.

import { editedFileName, editedTitle, exportMimeFor, recipeIsNoop } from '../../core/editor-helpers.js';
import { api, apiForGuild } from '../../core/api.js';
import { can, state } from '../../core/state.js';
import { notify } from '../../core/toast.js';
import { requestItemsReload } from '../../data.js';
import { startEditJob, startFileUpload, submitCompose } from '../uploads.js';
import { currentDeviceSettings, guildLayout, loadDeviceSettings, selectedDisplay } from '../settings.js';
import { createAvEditor } from './av.js';
import { openEditorFrame } from './frame.js';
import { createImageEditor } from './image.js';
import { montageFileKind } from './montage-model.js';

// A picture is read whole: the canvas works on its pixels. A sound or a video
// is never downloaded first: the media element streams it from its signed URL
// and seeks with range requests, so a long media opens as soon as its first
// bytes arrive.
async function fetchBlob(url) {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`HTTP ${response.status}`);
  }
  return response.blob();
}

// A read of one item must not hold the editor for the 15 s of a board read.
const ITEM_READ_TIMEOUT_MS = 5000;

// The item as the server sees it now: whether its media is still being
// imported, and a media URL signed for the next 45 to 60 minutes (the board's
// copy may expire within minutes). `null` when the server does not answer, or
// answers without a media URL. A background read: the editor shows its own
// wait, the activity bar stays out of it.
async function freshItem(guildId, itemId) {
  try {
    const body = await apiForGuild(guildId, 'GET', `/overlay/media-board/items/${encodeURIComponent(itemId)}`, null, {
      silent: true,
      timeoutMs: ITEM_READ_TIMEOUT_MS,
    });
    return body && body.item && body.item.mediaUrl ? body.item : null;
  } catch {
    return null;
  }
}

// A fresh signed URL for the media of a board item, when the one being read
// has expired. `null` when there is none to give.
async function freshMediaUrl(guildId, itemId) {
  const item = await freshItem(guildId, itemId);
  return item ? item.mediaUrl : null;
}

const IMPORT_WAIT = 'Import en cours : le média s’ouvrira dès qu’il sera prêt.';
const IMPORT_FAILED_HEADING = 'L’import n’a pas abouti';
const IMPORT_GONE = 'Le média a quitté le board avant d’être prêt : échec ou suppression.';
const IMPORT_FAILED = 'Le serveur n’a pas pu préparer ce média.';

// A media still being imported already has its card on the board, but the
// server refuses its file until it is ready. The editor says so and follows
// the board list, which the server's announcement updates once the media is
// ready: it then opens by itself. Resolves to the ready item, or null when the
// editor was closed or the import failed: a card added with the media leaves
// the board, one whose media was replaced stays with a failed media.
function waitForImport(item, guildId, frame) {
  return new Promise((resolve) => {
    let unsubscribe = () => {};
    const settle = (value) => {
      document.removeEventListener('livechat:items', check);
      unsubscribe();
      resolve(value);
    };
    function check() {
      if (state.activeGuildId !== guildId) {
        return;
      }
      const current = state.items.find((entry) => entry.id === item.id);
      if (current && current.failed) {
        frame.showError(IMPORT_FAILED, IMPORT_FAILED_HEADING);
        settle(null);
      } else if (current) {
        if (!current.processing) {
          settle(current);
        }
      } else if (state.itemsComplete) {
        // A partial list (first page) does not say the card is gone.
        frame.showError(IMPORT_GONE, IMPORT_FAILED_HEADING);
        settle(null);
      }
    }
    frame.showWaiting(IMPORT_WAIT);
    unsubscribe = frame.onClose(() => settle(null));
    document.addEventListener('livechat:items', check);
    check();
  });
}

// The item to edit once its media can be read: the server's fresh copy, or
// the board's when the server does not answer. Waits while it is imported;
// null, with the editor saying why, when its import failed.
async function readyItem(item, guildId, frame) {
  const current = (await freshItem(guildId, item.id)) || item;
  if (frame.isClosed()) {
    return null;
  }
  if (current.failed) {
    frame.showError(IMPORT_FAILED, IMPORT_FAILED_HEADING);
    return null;
  }
  if (!current.processing) {
    return current;
  }
  const ready = await waitForImport(current, guildId, frame);
  if (ready) {
    frame.showWaiting('Chargement du média…');
  }
  return ready;
}

// A replaced media is overwritten for good: the bar asks before it happens.
const REPLACE_CONFIRM = {
  title: 'Remplacer l’original\u00A0?',
  text: 'Le média du board sera écrasé définitivement. Son titre, ses favoris et son raccourci sont conservés, mais l’ancien fichier ne pourra pas être récupéré.',
  confirmLabel: 'Remplacer définitivement',
  cancelLabel: 'Garder l’original',
};

// A media can be edited by whoever may add its result to the board, or
// replace it.
export function canOpenEditor(item) {
  return Boolean(item && item.mediaUrl && (can('addMedia') || item.canEdit));
}

// The title typed in the editor bar is the same board field the detail drawer
// edits: saved at once, and the board behind the editor is refreshed.
async function renameItem(item, next) {
  const value = String(next ?? '').trim();
  const body = await api('PATCH', `/overlay/media-board/items/${encodeURIComponent(item.id)}`, { title: value });
  const saved = body && body.item && 'title' in body.item ? body.item.title : value || null;
  item.title = saved;
  requestItemsReload();
  return saved ?? '';
}

// Size of the active guild's display zone on this device, in physical pixels,
// when the shell knows it. `null` hides the capping hint in the editor.
async function displayZoneFor(guildId) {
  try {
    await loadDeviceSettings();
    const settings = currentDeviceSettings();
    if (!settings) {
      return null;
    }
    const displays = Array.isArray(settings.displays) ? settings.displays : [];
    const display = selectedDisplay(settings, displays);
    if (!display || !display.width || !display.height) {
      return null;
    }
    const layout = guildLayout(settings, guildId);
    const zone = { x: 0, y: 0, width: 1, height: 1, ...(layout.zone || {}) };
    return {
      width: Math.max(1, Math.round(zone.width * display.width)),
      height: Math.max(1, Math.round(zone.height * display.height)),
    };
  } catch {
    return null;
  }
}

async function editImage({ frame, item, title, blob, guildId }) {
  let editor = null;
  const mime = exportMimeFor(item.media.mime || blob.type);
  const displayZone = await displayZoneFor(guildId);
  if (frame.isClosed()) {
    return;
  }

  async function saveScale() {
    frame.setBusy('Enregistrement de la taille…');
    try {
      await api('PATCH', `/overlay/media-board/items/${encodeURIComponent(item.id)}`, {
        displayScalePercent: editor.displayScalePercent(),
      });
    } catch (error) {
      frame.setBusy(null);
      notify(error.message, true);
      return;
    }
    frame.close();
    requestItemsReload();
    notify('Taille d’affichage enregistrée.');
  }

  // Board fields given to the saved picture. A replaced item keeps its own
  // fields, only a changed scale is written. A copy takes the scale chosen here
  // and the original's message, which an upload never stores itself.
  function copiedFields(replace) {
    const fields = {};
    if (!replace || editor.scaleDirty()) {
      fields.displayScalePercent = editor.displayScalePercent();
    }
    if (!replace && item.message) {
      fields.message = item.message;
    }
    return fields;
  }

  async function save(replace) {
    frame.setBusy('Préparation de l’image…');
    let result;
    try {
      result = await editor.exportBlob(mime);
    } catch {
      frame.setBusy(null);
      notify('L’image n’a pas pu être préparée.', true);
      return;
    }
    const file = new File([result], editedFileName(title, mime), { type: mime });
    frame.close();
    startFileUpload({
      guildId,
      file,
      title: replace ? title : editedTitle(title),
      replaceItemId: replace ? item.id : null,
      itemPatch: copiedFields(replace),
    });
  }

  function refresh() {
    const pixels = editor.pixelsDirty();
    const scale = editor.scaleDirty();
    // Only the display size changed: no file to upload, just the item field.
    if (!pixels && scale) {
      frame.setActions(
        item.canEdit
          ? [{
              label: 'Enregistrer la taille',
              title: 'Agrandit l’image sur l’overlay sans toucher au fichier',
              primary: true,
              onClick: saveScale,
            }]
          : [],
      );
      return;
    }
    frame.setActions([
      item.canEdit
        ? { label: 'Remplacer l’original…', title: 'Écrase le média du board ; son titre, ses favoris et son raccourci sont conservés', danger: true, disabled: !pixels, onClick: () => frame.confirm(REPLACE_CONFIRM, () => save(true)) }
        : null,
      can('addMedia') ? { label: 'Enregistrer une copie', title: 'Ajoute le résultat au board sans toucher à l’original', primary: true, disabled: !pixels, onClick: () => save(false) } : null,
    ].filter(Boolean));
  }

  try {
    editor = await createImageEditor({
      blob,
      frame,
      onChange: refresh,
      allowDisplayScale: true,
      displayScalePercent: item.displayScalePercent ?? null,
      displayZone,
      durationSec: item.media.durationSec ?? null,
    });
  } catch {
    frame.showError('Ce format d’image ne peut pas être ouvert dans l’éditeur.');
    return;
  }
  if (frame.isClosed()) {
    editor.destroy();
    return;
  }
  frame.setEditor(editor);
  refresh();
  if (/gif/i.test(item.media.mime || blob.type || '')) {
    notify('GIF animé\u00A0: l’éditeur ne garde que sa première image.');
  }
}

// Sends the montage the editor holds as a compose job. The editor only closes
// once the server accepted it: a refused recipe stays fixable and its
// temporary sources stay alive. The sending message covers the editor: what
// lies over it closes, and nothing changes the montage while it is sent.
async function submitMontage({ editor, frame, guildId, title, refresh }) {
  const payload = editor.montagePayload({ title });
  if (!payload) {
    notify('Le montage contient un clip vide ou invalide.', true);
    return;
  }
  frame.setActions([]);
  frame.setBusy('Envoi du montage…');
  const result = await submitCompose({
    guildId,
    title: payload.title,
    sources: payload.sources,
    recipe: payload.recipe,
    mediaKind: payload.mediaKind,
  });
  if (!result.ok) {
    frame.setBusy(null);
    notify(result.message, true);
    refresh();
    return;
  }
  // The queued compose job owns exactly the sources the payload sent.
  editor.keepSources(payload.sources);
  frame.close();
}

async function editAudioVideo({ frame, item, title, guildId }) {
  const kind = item.media.kind;
  const displayZone = await displayZoneFor(guildId);
  let editor = null;
  if (frame.isClosed()) {
    return;
  }

  async function saveScale() {
    frame.setBusy('Enregistrement de la taille…');
    try {
      await api('PATCH', `/overlay/media-board/items/${encodeURIComponent(item.id)}`, {
        displayScalePercent: editor.displayScalePercent(),
      });
    } catch (error) {
      frame.setBusy(null);
      notify(error.message, true);
      return;
    }
    frame.close();
    requestItemsReload();
    notify('Taille d’affichage enregistrée.');
  }

  // The picture of the video on the board: the frame the player shows. It
  // applies at once, outside the edit recipe, so the user keeps the editor
  // open (the frame is read straight from the stored video).
  async function saveCover(atSec) {
    frame.setBusy('Enregistrement de la miniature…');
    try {
      await api('POST', `/overlay/media-board/items/${encodeURIComponent(item.id)}/cover`, { atSec });
    } catch (error) {
      frame.setBusy(null);
      notify(error.message, true);
      return;
    }
    frame.setBusy(null);
    requestItemsReload();
    notify('Miniature enregistrée.');
  }

  // Board fields given to the saved result. A replaced item keeps its own
  // fields, only a changed scale is written. A copy takes the scale chosen here
  // and the original's message, which a job never stores itself.
  function copiedFields(replace) {
    const fields = {};
    if (!replace || editor.scaleDirty()) {
      fields.displayScalePercent = editor.displayScalePercent();
    }
    if (!replace && item.message) {
      fields.message = item.message;
    }
    return fields;
  }

  async function save(replace) {
    if (editor.montageEdited && editor.montageEdited()) {
      if (replace) {
        notify('Un montage est exporté comme une nouvelle copie.', true);
        return;
      }
      await submitMontage({ editor, frame, guildId, title: editedTitle(title), refresh });
      return;
    }
    const recipe = editor.recipe();
    const output = editor.output();
    const itemPatch = copiedFields(replace);
    frame.close();
    startEditJob({
      guildId,
      itemId: item.id,
      title: replace ? title : editedTitle(title),
      recipe,
      replace,
      mediaKind: output === 'audio' ? 'audio' : output === 'gif' ? 'image' : kind,
      itemPatch,
    });
  }

  function refresh() {
    // The editor reports its first state while it is still being built.
    if (!editor) {
      return;
    }
    const problem = editor.problem();
    const montageEdited = Boolean(editor.montageEdited && editor.montageEdited());
    const edited = !recipeIsNoop(editor.recipe()) || montageEdited;
    const blocked = Boolean(problem) || !edited;
    frame.setStatus(problem || '');
    // Only the display size changed: nothing to encode, just the item field.
    if (!edited && !problem && editor.scaleDirty()) {
      frame.setActions(
        item.canEdit
          ? [{
              label: 'Enregistrer la taille',
              title: 'Agrandit le média sur l’overlay sans le réencoder',
              primary: true,
              onClick: saveScale,
            }]
          : [],
      );
      return;
    }
    frame.setActions([
      item.canEdit && editor.output() === 'same' && !montageEdited
        ? { label: 'Remplacer l’original…', title: 'Écrase le média du board ; son titre, ses favoris et son raccourci sont conservés', danger: true, disabled: blocked, onClick: () => frame.confirm(REPLACE_CONFIRM, () => save(true)) }
        : null,
      can('addMedia') ? { label: 'Enregistrer une copie', title: 'Ajoute le résultat au board sans toucher à l’original', primary: true, disabled: blocked, onClick: () => save(false) } : null,
    ].filter(Boolean));
  }

  try {
    editor = await createAvEditor({
      src: item.mediaUrl,
      file: { mime: item.media.mime || '', bytes: item.media.sizeBytes || 0 },
      renewMediaUrl: (itemId) => freshMediaUrl(guildId, itemId),
      kind,
      durationHint: item.media.durationSec,
      artworkUrl: item.artwork && item.artwork.url,
      title,
      frame,
      boardItemId: item.id,
      onChange: refresh,
      allowDisplayScale: true,
      displayScalePercent: item.displayScalePercent ?? null,
      displayZone,
      // The picture belongs to the media, which only its editor may change.
      onCover: kind === 'video' && item.canEdit ? saveCover : null,
    });
  } catch {
    frame.showError(kind === 'video' ? 'Cette vidéo ne peut pas être lue dans l’éditeur.' : 'Ce son ne peut pas être lu dans l’éditeur.');
    return;
  }
  if (frame.isClosed()) {
    editor.destroy();
    return;
  }
  frame.setEditor(editor);
  refresh();
}

// Opens the editor on a media of the board. `title` is the title shown for
// the item (its own, or the fallback the board derives from its source).
export async function openMediaEditor(item, title) {
  if (!canOpenEditor(item)) {
    return;
  }
  const guildId = state.activeGuildId;
  const frame = openEditorFrame({
    title,
    titleValue: item.title || '',
    rename: item.canEdit ? (next) => renameItem(item, next) : null,
  });
  const ready = await readyItem(item, guildId, frame);
  if (!ready || frame.isClosed()) {
    return;
  }
  if (ready.media.kind !== 'image') {
    await editAudioVideo({ frame, item: ready, title, guildId });
    return;
  }
  let blob = null;
  try {
    blob = await fetchBlob(ready.mediaUrl);
  } catch {
    blob = null;
  }
  if (frame.isClosed()) {
    return;
  }
  if (!blob) {
    frame.showError('L’image n’a pas pu être chargée depuis le serveur.');
    return;
  }
  await editImage({ frame, item: ready, title, blob, guildId });
}

// Opens the editor on local files, without any board media: each file gets
// its own lane at 0 s (the tracks of one recording, for instance), named after
// `labels[index]` ("Micro", "Discord"…). The files are uploaded as temporary
// montage sources; saving sends the montage to the server, which mixes the
// lanes, levels the loudness and adds the result to the board. A file the
// montage cannot use is left out, the others keep their own label.
export async function openMontageFromFiles(files, { labels = [], title = '' } = {}) {
  const entries = Array.from(files || [], (file, index) => ({ file, label: String(labels[index] ?? '') })).filter(
    (entry) => entry.file && montageFileKind(entry.file.name),
  );
  const list = entries.map((entry) => entry.file);
  if (list.length === 0) {
    notify('Choisis des fichiers vidéo ou audio.', true);
    return;
  }
  if (!can('addMedia')) {
    notify('Ton rôle ne permet pas d’ajouter un média au board.', true);
    return;
  }
  const guildId = state.activeGuildId;
  const fallback = String(title || '').trim() || list[0].name.replace(/\.[^.]+$/, '');
  let montageTitle = fallback;
  const frame = openEditorFrame({
    title: fallback,
    titleValue: fallback,
    rename: (next) => {
      montageTitle = String(next ?? '').trim() || fallback;
      return montageTitle;
    },
  });
  // The stage starts on one of the files, the first video or else the first
  // sound; the clips take over once the files are uploaded.
  const first = list.find((file) => montageFileKind(file.name) === 'video') || list[0];
  const objectUrl = URL.createObjectURL(first);
  let editor = null;

  function refresh() {
    if (!editor) {
      return;
    }
    const problem = editor.problem();
    frame.setStatus(problem || '');
    frame.setActions([
      {
        label: 'Enregistrer sur le board',
        title: 'Mixe les pistes, égalise le volume et ajoute le résultat au board',
        primary: true,
        disabled: Boolean(problem),
        onClick: () => submitMontage({ editor, frame, guildId, title: montageTitle, refresh }),
      },
    ]);
  }

  try {
    editor = await createAvEditor({
      src: objectUrl,
      kind: montageFileKind(first.name),
      title: fallback,
      frame,
      onChange: refresh,
      initialFiles: entries,
      // Media added from the board play from their signed URL.
      renewMediaUrl: (itemId) => freshMediaUrl(guildId, itemId),
    });
  } catch {
    URL.revokeObjectURL(objectUrl);
    frame.showError('Ce fichier ne peut pas être lu dans l’éditeur.');
    return;
  }
  const destroy = editor.destroy;
  editor.destroy = () => {
    destroy();
    URL.revokeObjectURL(objectUrl);
  };
  if (frame.isClosed()) {
    editor.destroy();
    return;
  }
  frame.setEditor(editor);
  refresh();
}

// Retouches a local picture before it is sent. `onDone(file)` receives the
// edited picture.
export async function openFileImageEditor(file, onDone) {
  const frame = openEditorFrame({ title: file.name });
  const mime = exportMimeFor(file.type);
  let editor = null;

  async function save() {
    frame.setBusy('Préparation de l’image…');
    try {
      const result = await editor.exportBlob(mime);
      const stem = file.name.replace(/\.[^.]+$/, '');
      frame.close();
      onDone(new File([result], editedFileName(stem, mime), { type: mime }));
    } catch {
      frame.setBusy(null);
      notify('L’image n’a pas pu être préparée.', true);
    }
  }

  const refresh = () => frame.setActions([{ label: 'Utiliser cette image', primary: true, disabled: !editor.isDirty(), onClick: save }]);
  try {
    editor = await createImageEditor({ blob: file, frame, onChange: refresh });
  } catch {
    frame.showError('Ce format d’image ne peut pas être ouvert dans l’éditeur.');
    return;
  }
  if (frame.isClosed()) {
    editor.destroy();
    return;
  }
  frame.setEditor(editor);
  refresh();
}
