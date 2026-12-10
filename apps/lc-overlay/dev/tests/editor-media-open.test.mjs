// Opening a board media in the editor (editor/index.js `openMediaEditor`).
//
// What this file protects:
//  - a media still being imported (`processing: true`: its card is already on
//    the board, but the server refuses its file until it is ready) is never
//    called unreadable: the editor says the import is running, loads by itself
//    once the board learns the media is ready (then says it is loading), can
//    be closed while it waits (even during its first read of the item), and
//    says so when the import fails (the card leaves the board, or stays with
//    a failed media, even one that had already failed when it was opened);
//    a whole reading of the board (after a reconnection) ends the wait like
//    the announcement of the one card; another ready media, a partial list or
//    another server's board never ends the wait;
//  - a sound or a video plays straight from its signed URL: the editor opens
//    without first downloading the whole file into memory (a long media took
//    minutes), with the server's fresh URL rather than the board's older one
//    (kept when the server gives none); these reads stay out of the activity
//    bar; a picture is still downloaded whole, and a refused one is reported;
//  - played from its URL, the media still goes through Web Audio (volumes
//    above 100 % stay audible), and the media summary keeps its type and
//    weight, without a file name made of the URL nor a made-up type;
//  - a signed URL that expires during the session is read again from a fresh
//    one, at the same place, the playback paused meanwhile then going on; a
//    failure that a fresh URL does not explain is reported, with a single
//    request to the server; once the editor is closed, nothing is read again,
//    played or reported;
//  - a media longer than the montage limit (1 h) is placed whole on the
//    timeline and saves through the classic edit, which has no length limit;
//    only a montage past the hour blocks its export, with a message saying
//    how to get it under.
//
// editor/index.js, av.js, the frame (its close subscriptions too), the montage
// timeline and data.js's board change path run for real over
// helpers/fake-editor-dom.mjs; the server is a stand-in behind `guild_api`,
// and media URLs answer through the fake media element (`error: true` is the
// server's 404 for a media that is not ready).

import assert from 'node:assert/strict';
import { after, test } from 'node:test';

import { activityCount } from '../../web/app/core/activity.js';
import { state } from '../../web/app/core/state.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { openMediaEditor } = await import('../../web/app/views/editor/index.js');
const { openEditorFrame } = await import('../../web/app/views/editor/frame.js');
const { applyBoardChange, loadItems } = await import('../../web/app/data.js');

after(() => dom.restore());

const GUILD = 'guild-1';
const BOARD_URL = 'https://api.test/overlay/media-board/media/a-7?clientId=c-1&exp=1000&sig=board';
const FRESH_URL = 'https://api.test/overlay/media-board/media/a-7?clientId=c-1&exp=5000&sig=fresh';
const RENEWED_URL = 'https://api.test/overlay/media-board/media/a-7?clientId=c-1&exp=9000&sig=renewed';
// Longer than the compose job's hour (MAX_PROJECT_SEC).
const LONG_SEC = 3900;

// --- document events ---------------------------------------------------------
// The fake document drops its listeners; this file needs the board's
// `livechat:*` events to reach the editor, so it gives the document a real,
// minimal event bus.
let documentListeners = new Map();
dom.document.addEventListener = (type, listener) => {
  if (!documentListeners.has(type)) {
    documentListeners.set(type, []);
  }
  documentListeners.get(type).push(listener);
};
dom.document.removeEventListener = (type, listener) => {
  documentListeners.set(
    type,
    (documentListeners.get(type) || []).filter((entry) => entry !== listener),
  );
};
dom.document.dispatchEvent = (event) => {
  for (const listener of [...(documentListeners.get(event.type) || [])]) {
    listener(event);
  }
  return true;
};

// --- Web Audio stand-in --------------------------------------------------------
let elementSources = [];

class FakeAudioContext {
  constructor() {
    this.currentTime = 0;
    this.sampleRate = 48000;
    this.state = 'running';
    this.destination = { name: 'destination' };
  }

  resume() {
    return Promise.resolve();
  }

  close() {
    return Promise.resolve();
  }

  createGain() {
    return { gain: { value: 1 }, connect() {}, disconnect() {} };
  }

  createMediaElementSource(element) {
    elementSources.push(element);
    return { connect() {} };
  }
}

// --- server stand-in -----------------------------------------------------------
// `server.item` is what `GET /overlay/media-board/items/{id}` answers; null
// answers 404 item_not_found. `server.hold`, a promise, keeps the answer in
// flight until it settles.
let server = { item: null, reads: [], hold: null, lists: 0 };
let fetched = [];

function boardItem(overrides = {}) {
  return {
    id: 'item-7',
    title: 'Live complet',
    canEdit: true,
    processing: false,
    mediaUrl: BOARD_URL,
    mediaUrlExpiresAt: 1000 * 1000,
    media: {
      id: 'a-7',
      kind: 'video',
      mime: 'video/mp4',
      durationSec: 42,
      width: 1280,
      height: 720,
      sizeBytes: 52_428_800,
    },
    ...overrides,
  };
}

// `downloads`: 'endless' is a whole file that takes forever to arrive (nothing
// may wait for it); 'refused' is the server's 404 for a media still being
// imported, as the board's signed route answers it.
function resetWorld({ item = boardItem(), serverItem = item, downloads = 'endless' } = {}) {
  dom.reset();
  documentListeners = new Map();
  elementSources = [];
  fetched = [];
  server = { item: serverItem, reads: [], hold: null, lists: 0 };
  state.activeGuildId = GUILD;
  state.page = 'guild';
  state.tab = 'queue';
  state.info = { permissions: { addMedia: true } };
  state.items = [item];
  state.itemsLoaded = true;
  state.itemsComplete = true;
  state.uploads.length = 0;
  window.AudioContext = FakeAudioContext;
  globalThis.fetch = (url) => {
    fetched.push(String(url));
    return downloads === 'refused'
      ? Promise.resolve({ ok: false, status: 404, blob: async () => new Blob([]), arrayBuffer: async () => new ArrayBuffer(0) })
      : new Promise(() => {});
  };
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    const payload = args && args.payload;
    if (command === 'guild_api' && payload && payload.method === 'GET' && payload.path === `/overlay/media-board/items/${item.id}`) {
      server.reads.push(payload.path);
      if (server.hold) {
        await server.hold;
      }
      return server.item
        ? { ok: true, status: 200, body: { item: structuredClone(server.item) } }
        : { ok: false, status: 404, body: { error: 'item_not_found' } };
    }
    // The board's whole list, one page: what a reconnection reads again.
    if (command === 'guild_api' && payload && payload.method === 'GET' && payload.path.startsWith('/overlay/media-board/items?')) {
      server.lists += 1;
      const items = server.item ? [structuredClone(server.item)] : [];
      return { ok: true, status: 200, body: { items, nextCursor: null, total: items.length } };
    }
    return { ok: true, status: 200, body: {} };
  };
  return item;
}

async function flush() {
  for (let round = 0; round < 30; round += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

// A wait the test ends itself: `promise` settles on `release()`.
function held() {
  let release = () => {};
  const promise = new Promise((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

function errorToasts() {
  return dom.toasts().filter((toast) => toast.error).map((toast) => toast.message);
}

function openedEditor() {
  return dom.document.getElementById('dialog-root').querySelector('.editor');
}

function stageOf(editor) {
  return editor.querySelector('.editor-stage');
}

function stageVideo() {
  return dom.findCreated((node) => node.tagName === 'VIDEO');
}

// The video media answers like the server's signed route: `ready` gives its
// metadata, otherwise the 404 of a media still being imported.
function serveVideo(url, { ready = true, durationSec = 42 } = {}) {
  dom.setMediaMetadata(url, ready ? { durationSec, videoWidth: 1280, videoHeight: 720 } : { error: true });
}

function infoRows(editor) {
  const info = editor.querySelector('.editor-info');
  return info ? info.querySelectorAll('dt').map((term) => [term.textContent, term.parentElement.querySelector('dd').textContent]) : [];
}

function closeButton(editor) {
  return editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer l’éditeur');
}

function playButton(editor) {
  return editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Lire le média');
}

function actionButton(editor, label) {
  return editor.querySelector('.editor-actions').querySelectorAll('button').find((node) => node.textContent === label) || null;
}

function statusText(editor) {
  return editor.querySelector('.editor-status').textContent;
}

// A key pressed in the editor: the frame's document listener routes it.
function pressKey(key, extra = {}) {
  dom.document.dispatchEvent({
    type: 'keydown',
    key,
    shiftKey: false,
    ctrlKey: false,
    metaKey: false,
    altKey: false,
    target: openedEditor(),
    preventDefault() {},
    stopPropagation() {},
    ...extra,
  });
}

function longItem() {
  const item = boardItem();
  return { ...item, media: { ...item.media, durationSec: LONG_SEC } };
}

// --- a media still being imported ------------------------------------------------

test('un média encore en import n’est pas déclaré illisible : l’éditeur dit que l’import continue', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true, mediaUrl: FRESH_URL }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  serveVideo(FRESH_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  const editor = openedEditor();
  assert.ok(editor, 'le cadre de l’éditeur est ouvert');
  const stage = stageOf(editor);
  assert.equal(stage.querySelector('h2'), null, 'aucune erreur n’est affichée');
  assert.doesNotMatch(stage.textContent, /illisible/i);
  const note = stage.querySelector('.editor-loading');
  assert.ok(note, 'la scène affiche l’attente');
  assert.equal(note.textContent, 'Import en cours : le média s’ouvrira dès qu’il sera prêt.');
  assert.equal(note.getAttribute('role'), 'status', 'l’attente est annoncée aux lecteurs d’écran');
  assert.equal(stageVideo(), null, 'le fichier refusé par le serveur n’est pas chargé');
  assert.deepEqual(fetched, [], 'rien n’est téléchargé pendant l’attente');
});

test('l’éditeur se charge tout seul quand le board apprend que le média est prêt', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  assert.equal(stageVideo(), null);

  // The server finished the import: it announces `board.changed updated`, the
  // board reads the item again and gets a ready media under a new signed URL.
  server.item = boardItem({ processing: false, mediaUrl: FRESH_URL });
  const firstBytes = held();
  dom.setMediaMetadata(FRESH_URL, { durationSec: 42, videoWidth: 1280, videoHeight: 720, hold: firstBytes.promise });
  await applyBoardChange({ guildId: GUILD, itemId: item.id, change: 'updated' });
  await flush();
  assert.equal(
    openedEditor().querySelector('.editor-loading').textContent,
    'Chargement du média…',
    'l’import fini, la scène dit que le média se charge',
  );
  firstBytes.release();
  await flush();

  const editor = openedEditor();
  assert.ok(editor, 'le même éditeur reste ouvert');
  assert.equal(stageOf(editor).querySelector('h2'), null, 'aucune erreur');
  const video = stageVideo();
  assert.ok(video, 'la vidéo est sur la scène');
  assert.equal(video.src, FRESH_URL, 'l’éditeur lit l’adresse du média prêt');
  assert.equal(editor.querySelectorAll('.montage-clip').length, 1, 'le média est posé sur la timeline');
  assert.equal(editor.querySelector('.editor-loading'), null, 'l’attente a disparu');
});

test('un changement du board qui laisse le média en import ne fait rien', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  await applyBoardChange({ guildId: GUILD, itemId: item.id, change: 'updated' });
  await flush();
  const editor = openedEditor();
  assert.equal(stageVideo(), null, 'toujours rien à charger');
  assert.match(editor.querySelector('.editor-loading').textContent, /^Import en cours/);
});

test('fermer l’éditeur pendant l’attente : il ne revient pas quand le média est prêt', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  const editor = openedEditor();
  closeButton(editor).click();
  assert.equal(openedEditor(), null, 'l’attente se ferme sans confirmation');
  assert.equal(documentListeners.get('livechat:items')?.length ?? 0, 0, 'fermé, l’éditeur cesse aussitôt d’écouter le board');

  server.item = boardItem({ processing: false, mediaUrl: FRESH_URL });
  serveVideo(FRESH_URL);
  await applyBoardChange({ guildId: GUILD, itemId: item.id, change: 'updated' });
  await flush();
  assert.equal(openedEditor(), null, 'aucun éditeur ne se rouvre');
  assert.equal(stageVideo(), null, 'aucun média n’est chargé');
  assert.equal(documentListeners.get('livechat:items')?.length ?? 0, 0, 'l’éditeur fermé n’écoute plus le board');
});

test('un import qui échoue est signalé à la place de l’attente', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  // A failed import removes its card: `board.changed deleted`.
  server.item = null;
  await applyBoardChange({ guildId: GUILD, itemId: item.id, change: 'deleted' });
  await flush();
  const editor = openedEditor();
  const stage = stageOf(editor);
  // The editor's empty state, like every message that replaces the media.
  assert.equal(stage.querySelector('.empty').querySelector('h2').textContent, 'L’import n’a pas abouti');
  assert.equal(
    stage.querySelector('.empty').querySelector('p').textContent,
    'Le média a quitté le board avant d’être prêt : échec ou suppression.',
  );
  assert.equal(stageVideo(), null);
  assert.equal(documentListeners.get('livechat:items')?.length ?? 0, 0, 'plus rien n’est attendu');
});

// A card whose media is replaced keeps its place on the board when the new
// media fails: the server announces it `updated`, with a failed media.
test('un import qui échoue sur une carte qui reste au board est signalé à la place de l’attente', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  server.item = boardItem({ processing: false, failed: true });
  await applyBoardChange({ guildId: GUILD, itemId: item.id, change: 'updated' });
  await flush();
  const empty = stageOf(openedEditor()).querySelector('.empty');
  assert.ok(empty, 'l’attente laisse place à un message');
  assert.equal(empty.querySelector('h2').textContent, 'L’import n’a pas abouti');
  assert.equal(empty.querySelector('p').textContent, 'Le serveur n’a pas pu préparer ce média.');
  assert.equal(stageVideo(), null, 'le média en échec n’est pas chargé');
  assert.equal(documentListeners.get('livechat:items')?.length ?? 0, 0, 'plus rien n’est attendu');
});

test('un média dont l’import a déjà échoué est signalé dès l’ouverture, sans attente', async () => {
  const item = resetWorld({ item: boardItem({ failed: true }), serverItem: boardItem({ failed: true, mediaUrl: FRESH_URL }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  serveVideo(FRESH_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  const stage = stageOf(openedEditor());
  assert.equal(stage.querySelector('.editor-loading'), null, 'aucune attente');
  assert.equal(stage.querySelector('.empty').querySelector('h2').textContent, 'L’import n’a pas abouti');
  assert.equal(stage.querySelector('.empty').querySelector('p').textContent, 'Le serveur n’a pas pu préparer ce média.');
  assert.equal(stageVideo(), null, 'rien n’est chargé');
  assert.deepEqual(errorToasts(), [], 'le message tient dans l’éditeur');
  assert.equal(documentListeners.get('livechat:items')?.length ?? 0, 0, 'rien n’est attendu');
});

// The WebSocket came back after the server announced the ready media: the
// announcement is lost, the board is read again whole (reconnection, or the
// fallback of a change it could not apply alone).
test('une relecture complète du board qui trouve le média prêt ouvre l’éditeur', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  assert.equal(stageVideo(), null);
  server.item = boardItem({ processing: false, mediaUrl: FRESH_URL });
  serveVideo(FRESH_URL);
  await loadItems({ force: true, quiet: true });
  await flush();
  assert.equal(server.lists, 1, 'le board entier est relu');
  const video = stageVideo();
  assert.ok(video, 'le média prêt est chargé sans annonce de la carte seule');
  assert.equal(video.src, FRESH_URL);
  assert.equal(openedEditor().querySelector('.editor-loading'), null, 'l’attente a disparu');
});

test('l’attente ne finit ni sur un autre média prêt, ni sur une liste partielle, ni sur le board d’un autre serveur', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  void openMediaEditor(item, 'Live complet');
  await flush();
  async function announce() {
    dom.document.dispatchEvent({ type: 'livechat:items' });
    await flush();
  }
  function stillWaiting(why) {
    assert.match(openedEditor().querySelector('.editor-loading')?.textContent ?? '', /^Import en cours/, why);
    assert.equal(stageVideo(), null, why);
  }
  // Another media of the board, ready, listed first.
  const other = boardItem({ id: 'item-8', title: 'Autre', mediaUrl: FRESH_URL });
  serveVideo(FRESH_URL);
  state.items = [other, item];
  await announce();
  stillWaiting('un autre média prêt ne prend pas la place de celui qui s’importe');
  // The first page of the board, which does not list the card (yet).
  state.itemsComplete = false;
  state.items = [other];
  await announce();
  stillWaiting('une liste partielle ne dit pas que la carte est partie');
  // Another server's whole board, without this card.
  state.activeGuildId = 'guild-2';
  state.itemsComplete = true;
  state.items = [];
  await announce();
  stillWaiting('le board d’un autre serveur ne dit rien de cet import');
});

test('fermer l’éditeur pendant la lecture de l’élément : rien n’attend l’import ensuite', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: true }), downloads: 'refused' });
  serveVideo(BOARD_URL, { ready: false });
  const answer = held();
  server.hold = answer.promise;
  const activityBefore = activityCount();
  void openMediaEditor(item, 'Live complet');
  await flush();
  assert.deepEqual(server.reads, [`/overlay/media-board/items/${item.id}`], 'l’élément est demandé au serveur');
  assert.equal(activityCount(), activityBefore, 'cette lecture de fond laisse la barre d’activité à l’écart');
  closeButton(openedEditor()).click();
  answer.release();
  await flush();
  assert.equal(openedEditor(), null);
  assert.equal(documentListeners.get('livechat:items')?.length ?? 0, 0, 'l’éditeur fermé n’attend pas la fin de l’import');
});

test('le cadre de l’éditeur : un abonnement à sa fermeture se retire', () => {
  dom.reset();
  const frame = openEditorFrame({ title: 'Cadre' });
  const calls = [];
  const unsubscribe = frame.onClose(() => calls.push('retiré'));
  frame.onClose(() => calls.push('gardé'));
  unsubscribe();
  frame.close();
  assert.deepEqual(calls, ['gardé']);
});

test('un média que le serveur dit prêt s’ouvre sans attente, même si la carte n’est pas à jour', async () => {
  const item = resetWorld({ item: boardItem({ processing: true }), serverItem: boardItem({ processing: false, mediaUrl: FRESH_URL }) });
  serveVideo(BOARD_URL, { ready: false });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  assert.ok(video, 'l’éditeur s’ouvre directement');
  assert.equal(video.src, FRESH_URL);
  assert.equal(openedEditor().querySelector('.editor-loading'), null);
});

// --- played from its URL -------------------------------------------------------------

test('une vidéo du board s’ouvre en lisant son adresse, sans télécharger le fichier avant', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(BOARD_URL);
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const editor = openedEditor();
  const video = stageVideo();
  assert.ok(video, 'la vidéo est sur la scène alors que le téléchargement n’est jamais fini');
  assert.equal(video.src, FRESH_URL, 'l’adresse fraîche du serveur, pas celle du board qui expire plus tôt');
  assert.equal(editor.querySelectorAll('.montage-clip').length, 1, 'le média est posé sur la timeline');
  assert.deepEqual(fetched, [], 'une vidéo seule n’est jamais téléchargée en entier');
});

test('sans réponse du serveur, l’éditeur garde l’adresse du board', async () => {
  const item = resetWorld({ serverItem: null });
  serveVideo(BOARD_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  assert.ok(video);
  assert.equal(video.src, BOARD_URL);
});

test('une réponse du serveur sans adresse de média laisse l’éditeur sur celle du board', async () => {
  const answered = boardItem();
  delete answered.mediaUrl;
  const item = resetWorld({ serverItem: answered });
  serveVideo(BOARD_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  assert.equal(stageVideo()?.src, BOARD_URL);
});

test('lue depuis son adresse, la vidéo passe par Web Audio : le volume au-delà de 100 % reste audible', async () => {
  const item = resetWorld();
  serveVideo(BOARD_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  // Without CORS mode, Web Audio would only get silence from a remote media.
  assert.equal(video.getAttribute('crossorigin'), 'anonymous');
  openedEditor().querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Lire le média').click();
  await flush();
  assert.deepEqual(elementSources, [video], 'la vidéo est branchée sur un nœud de gain');
  // A browser refuses a second source node for the same element.
  openedEditor().querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Mettre en pause').click();
  await flush();
  assert.equal(video.paused, true, 'la lecture est en pause');
  playButton(openedEditor()).click();
  await flush();
  assert.equal(video.paused, false, 'la lecture a repris');
  assert.deepEqual(elementSources, [video], 'reprendre la lecture garde le même branchement');
});

test('le résumé garde le type et le poids du média, sans nom tiré de son adresse', async () => {
  const item = resetWorld();
  serveVideo(BOARD_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const rows = infoRows(openedEditor());
  assert.deepEqual(
    rows.filter(([label]) => ['Fichier', 'Type', 'Poids'].includes(label)),
    [
      ['Type', 'Vidéo · MP4'],
      ['Poids', '50 Mo'],
    ],
  );
});

test('sans type connu, le résumé n’en invente pas un', async () => {
  const base = boardItem();
  const item = resetWorld({ item: { ...base, media: { ...base.media, mime: null } }, serverItem: null });
  serveVideo(BOARD_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const rows = infoRows(openedEditor());
  assert.deepEqual(rows.filter(([label]) => label === 'Type'), []);
  assert.deepEqual(rows.filter(([label]) => label === 'Poids'), [['Poids', '50 Mo']], 'le reste du résumé est là');
});

// --- a picture ------------------------------------------------------------------------

// Enough of an <img> for the picture editor: it decodes at once, 640 × 360.
class FakeImage {
  constructor() {
    this.naturalWidth = 640;
    this.naturalHeight = 360;
    this.width = 640;
    this.height = 360;
    this.src = '';
  }

  decode() {
    return Promise.resolve();
  }
}

function pictureItem() {
  const base = boardItem({ title: 'Affiche' });
  return { ...base, media: { ...base.media, kind: 'image', mime: 'image/png', durationSec: 0 } };
}

test('une image du board est lue entière, puis éditée', async () => {
  const item = resetWorld({ item: pictureItem(), serverItem: null });
  globalThis.Image = FakeImage;
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    return { ok: true, status: 200, blob: async () => new Blob(['png'], { type: 'image/png' }) };
  };
  try {
    void openMediaEditor(item, 'Affiche');
    await flush();
    const editor = openedEditor();
    assert.deepEqual(fetched, [BOARD_URL], 'le fichier de l’image est téléchargé');
    assert.equal(stageVideo(), null);
    assert.equal(stageOf(editor).querySelector('h2'), null, 'aucune erreur');
    assert.ok(stageOf(editor).querySelector('canvas'), 'l’image est sur la scène');
  } finally {
    delete globalThis.Image;
  }
});

test('une image que le serveur refuse : l’éditeur le dit', async () => {
  const item = resetWorld({ item: pictureItem(), serverItem: null, downloads: 'refused' });
  void openMediaEditor(item, 'Affiche');
  await flush();
  const stage = stageOf(openedEditor());
  assert.deepEqual(fetched, [BOARD_URL]);
  assert.equal(stage.querySelector('.empty').querySelector('h2').textContent, 'Média illisible');
  assert.equal(stage.querySelector('.empty').querySelector('p').textContent, 'L’image n’a pas pu être chargée depuis le serveur.');
});

// --- a signed URL that expires during the session -------------------------------

test('une adresse expirée en cours de session est relue depuis une adresse fraîche, et la lecture reprend', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const editor = openedEditor();
  const video = stageVideo();
  playButton(editor).click();
  await flush();
  assert.equal(video.paused, false, 'la vidéo joue');
  // Past its expiry the server refuses the next read: the element stops.
  server.item = boardItem({ mediaUrl: RENEWED_URL });
  serveVideo(RENEWED_URL);
  const answer = held();
  server.hold = answer.promise;
  const activityBefore = activityCount();
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(video.paused, true, 'la lecture attend l’adresse fraîche, la tête ne file pas sans image');
  assert.ok(playButton(editor), 'le bouton dit que la lecture est arrêtée');
  assert.equal(activityCount(), activityBefore, 'la demande de l’adresse se fait sans barre d’activité');
  answer.release();
  await flush();
  assert.equal(video.src, RENEWED_URL, 'le média est relu depuis l’adresse fraîche');
  assert.equal(video.paused, false, 'la lecture reprend');
  assert.deepEqual(dom.toasts(), []);
});

test('à l’arrêt, une adresse expirée est relue sans lancer la lecture', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  server.item = boardItem({ mediaUrl: RENEWED_URL });
  serveVideo(RENEWED_URL);
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(video.src, RENEWED_URL);
  assert.equal(video.paused, true, 'la vidéo reste en pause');
});

test('une erreur de lecture qu’une adresse fraîche n’explique pas est signalée', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  // The server still signs the same URL: it had not expired.
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(video.src, FRESH_URL);
  assert.deepEqual(dom.toasts(), [{ message: 'Impossible de lire ce média.', error: true }]);
});

test('un média que le serveur ne signe plus (retiré du board) est signalé, sans changer d’adresse', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  server.item = null;
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(video.src, FRESH_URL);
  assert.deepEqual(errorToasts(), ['Impossible de lire ce média.']);
});

test('une adresse fraîche illisible elle aussi : une seule demande au serveur, puis l’erreur', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  server.item = boardItem({ mediaUrl: RENEWED_URL });
  serveVideo(RENEWED_URL, { ready: false });
  server.reads = [];
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(server.reads.length, 1, 'l’échec de l’adresse fraîche ne relance pas de demande');
  assert.deepEqual(errorToasts(), ['Impossible de lire ce média.']);
});

// Closes the editor while the server's answer to a renewal is in flight;
// `answered` is the item it then gives (null: refused).
async function closeDuringRenewal(answered) {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  serveVideo(RENEWED_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  const answer = held();
  server.hold = answer.promise;
  server.item = answered;
  video.dispatchEvent({ type: 'error' });
  await flush();
  closeButton(openedEditor()).click();
  answer.release();
  await flush();
  assert.equal(openedEditor(), null);
  return video;
}

test('fermer l’éditeur pendant qu’une adresse est renouvelée : l’adresse arrivée ensuite n’est pas lue', async () => {
  const video = await closeDuringRenewal(boardItem({ mediaUrl: RENEWED_URL }));
  assert.equal(video.src, '', 'le média fermé reste vide');
  assert.deepEqual(dom.toasts(), []);
});

test('fermer l’éditeur pendant qu’une adresse est renouvelée : un refus arrivé ensuite n’est pas signalé', async () => {
  const video = await closeDuringRenewal(null);
  assert.equal(video.src, '');
  assert.deepEqual(dom.toasts(), [], 'l’éditeur fermé ne dit plus rien');
});

test('fermer l’éditeur pendant la relecture : la lecture ne repart pas', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  playButton(openedEditor()).click();
  await flush();
  assert.equal(video.paused, false);
  server.item = boardItem({ mediaUrl: RENEWED_URL });
  const firstBytes = held();
  dom.setMediaMetadata(RENEWED_URL, { durationSec: 42, videoWidth: 1280, videoHeight: 720, hold: firstBytes.promise });
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(video.src, RENEWED_URL, 'la relecture a commencé');
  closeButton(openedEditor()).click();
  firstBytes.release();
  await flush();
  assert.equal(video.paused, true, 'rien ne rejoue après la fermeture');
  assert.deepEqual(dom.toasts(), []);
});

test('une erreur du média après la fermeture de l’éditeur ne relit rien et ne dit rien', async () => {
  const item = resetWorld({ serverItem: boardItem({ mediaUrl: FRESH_URL }) });
  serveVideo(FRESH_URL);
  void openMediaEditor(item, 'Live complet');
  await flush();
  const video = stageVideo();
  closeButton(openedEditor()).click();
  server.reads = [];
  // A browser may report the emptied element as an error.
  video.dispatchEvent({ type: 'error' });
  await flush();
  assert.deepEqual(server.reads, []);
  assert.equal(video.src, '');
  assert.deepEqual(dom.toasts(), []);
});

// --- a media longer than the montage limit ------------------------------------------

test('un média de plus d’une heure s’ouvre posé entier et s’enregistre par l’édition classique', async () => {
  const item = resetWorld({ item: longItem(), serverItem: null });
  serveVideo(BOARD_URL, { durationSec: LONG_SEC });
  void openMediaEditor(item, 'Live complet');
  await flush();
  const editor = openedEditor();
  assert.equal(editor.querySelectorAll('.montage-clip').length, 1, 'le média est posé sur la timeline');
  assert.deepEqual(dom.toasts(), [], 'aucun refus de pose');
  assert.equal(statusText(editor), '');
  // The cut tool removes the first ten minutes: an edit of the one media.
  stageVideo().currentTime = 600;
  pressKey('o');
  pressKey('Delete');
  await flush();
  assert.equal(statusText(editor), '', 'aucune limite de durée');
  assert.ok(actionButton(editor, 'Remplacer l’original…'), 'ce n’est pas un montage');
  const copy = actionButton(editor, 'Enregistrer une copie');
  assert.equal(copy.disabled, false);
  copy.click();
  await flush();
  assert.equal(openedEditor(), null);
  const jobs = state.uploads.map((entry) => [entry.kind, entry.itemId, entry.recipe && entry.recipe.segments]);
  assert.deepEqual(jobs, [['edit', item.id, [[600, LONG_SEC]]]], 'une édition classique, pas un montage');
});

test('un montage de plus d’une heure ne s’enregistre pas, et le message dit comment y remédier', async () => {
  const item = resetWorld({ item: longItem(), serverItem: null });
  serveVideo(BOARD_URL, { durationSec: LONG_SEC });
  void openMediaEditor(item, 'Live complet');
  await flush();
  const editor = openedEditor();
  // A cut one second in makes two clips: a montage of 65 minutes.
  pressKey('ArrowRight', { shiftKey: true });
  await flush();
  pressKey('s');
  await flush();
  assert.equal(editor.querySelectorAll('.montage-clip').length, 2);
  assert.equal(statusText(editor), 'Un montage dure 1 h au plus : raccourcis-le pour l’enregistrer.');
  assert.equal(actionButton(editor, 'Enregistrer une copie').disabled, true);
  assert.equal(actionButton(editor, 'Remplacer l’original…'), null, 'un montage part en copie');
  // The long piece is the one selected after the cut: without it, the
  // montage lasts one second and saves.
  pressKey('Delete');
  await flush();
  assert.equal(editor.querySelectorAll('.montage-clip').length, 1);
  assert.equal(statusText(editor), '');
  assert.equal(actionButton(editor, 'Enregistrer une copie').disabled, false);
});
