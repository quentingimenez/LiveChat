// A file whose SHA-256 the server already knows: every answer the board can get
// from the shell once the digest is sent.
//
// What this file protects:
//  - the server answers from its cache without an upload session: the shell
//    closes the upload and `media_upload_finish` returns the `202`;
//  - the cached copy disappears after that `202` (`cache_miss`): the file is
//    still on the board, so its bytes are sent, once, without the digest;
//  - any other failure is shown as before, and can be retried;
//  - the list read after a reconnection follows the same rules, and an answer
//    asked before the bytes were sent again does not fail the new upload.
//
// The real `startFileUpload` runs on a fake DOM; only the Tauri bridge is
// simulated, with the answers of the Rust shell (`net/upload.rs`).

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const DIGEST = '0f'.repeat(32);
const GUILD = 'guild-1';

const dom = installFakeEditorDom();
// The board polls while a card is converting: a failed test must not keep the
// process alive.
const realSetInterval = globalThis.setInterval;
globalThis.setInterval = (...args) => realSetInterval(...args).unref();
after(() => {
  globalThis.setInterval = realSetInterval;
  dom.restore();
});

let ingestionListener = null;
dom.window.__TAURI_INTERNALS__.transformCallback = (callback) => {
  ingestionListener = callback;
  return 1;
};

// The board asks for the ingestion list when a guild is connected again.
const documentListeners = new Map();
dom.document.addEventListener = (type, listener) => documentListeners.set(type, listener);

function reconnect() {
  documentListeners.get('livechat:guild-connected')({ detail: { guildId: GUILD } });
}

// What the fake shell was asked, and the answers it gives to each start.
const requests = [];
let answers = [];
let open = null;
let ingestionList = async () => [];

dom.window.__TAURI_INTERNALS__.invoke = async (command, args) => {
  requests.push({ command, args });
  if (command === 'media_upload_start') {
    open = answers.shift();
    assert.ok(open, 'an upload was started without an expected answer');
    return { uploadId: `upload-${starts().length}` };
  }
  if (command === 'media_upload_chunk') {
    if (open.closed) {
      throw 'upload_closed';
    }
    return null;
  }
  if (command === 'media_upload_finish') {
    if (open.beforeFinish) {
      open.beforeFinish();
    }
    return { ok: true, status: 202, body: { ingestionId: open.ingestionId } };
  }
  if (command === 'guild_api' && args.payload.path === '/overlay/media-board/ingestions') {
    return { ok: true, status: 200, body: { items: await ingestionList() } };
  }
  return { ok: true, status: 200, body: {} };
};

const { initUploadIngestion, retryUpload, startFileUpload } = await import('../../web/app/views/uploads.js');
const { state } = await import('../../web/app/core/state.js');
initUploadIngestion();

// The shell answers from the cache: no byte goes further than the shell.
const fromCache = (ingestionId, extra = {}) => ({ closed: true, ingestionId, ...extra });
// The shell opens a session and sends the bytes.
const fromBytes = (ingestionId, extra = {}) => ({ closed: false, ingestionId, ...extra });

function commands(name) {
  return requests.filter((request) => request.command === name);
}

function starts() {
  return commands('media_upload_start').map((request) => request.args.payload);
}

// A file of three chunks (4 MiB each in `uploads.js`), without the real bytes.
const CHUNKS = 3;

function file() {
  return {
    name: 'clip.mp4',
    type: 'video/mp4',
    size: CHUNKS * 4 * 1024 * 1024,
    slice: () => ({ arrayBuffer: async () => new Uint8Array([1, 2, 3, 4]).buffer }),
  };
}

function ingestion(ingestionId, result) {
  ingestionListener({ payload: { guildId: GUILD, ingestionId, ...result } });
}

const cacheMiss = { ok: false, error: { code: 'cache_miss' } };

async function until(predicate, label) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (predicate()) {
      return;
    }
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.fail(`timed out waiting for ${label}`);
}

async function settle() {
  for (let attempt = 0; attempt < 10; attempt += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

function converting(entry, ingestionId) {
  return until(
    () => entry.status === 'converting' && entry.ingestionId === ingestionId,
    `${ingestionId} to be converting (status: ${entry.status}, error: ${entry.error})`,
  );
}

beforeEach(() => {
  dom.reset();
  requests.length = 0;
  answers = [];
  open = null;
  ingestionList = async () => [];
  state.uploads.length = 0;
  // Another guild is on screen: no board reload is needed to finish.
  state.activeGuildId = 'guild-2';
});

test('un fichier déjà connu du serveur passe à la conversion sans session', async () => {
  answers = [fromCache('ing-1')];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });

  await converting(entry, 'ing-1');
  assert.equal(starts().length, 1);
  assert.equal(starts()[0].sha256, DIGEST);
  assert.equal(starts()[0].forceRefresh, false);
  // The shell refused the first chunk: the board reads the answer at once.
  assert.equal(commands('media_upload_chunk').length, 1);
  assert.equal(commands('media_upload_cancel').length, 0);

  ingestion('ing-1', { ok: true, created: true, itemId: 'item-1' });
  await until(() => !state.uploads.includes(entry), 'the provisional card to leave');
});

test('un cache_miss renvoie les octets du fichier, sans l’empreinte', async () => {
  let whileSending = null;
  answers = [
    fromCache('ing-1'),
    fromBytes('ing-2', { beforeFinish: () => { whileSending = { ...entry }; } }),
  ];
  const entry = startFileUpload({
    guildId: GUILD,
    file: file(),
    title: 'Mon clip',
    message: 'Bonjour',
    playOnce: true,
    displayDurationSec: 12,
    sha256: DIGEST,
  });
  await converting(entry, 'ing-1');
  assert.equal(commands('media_upload_chunk').length, 1);

  ingestion('ing-1', cacheMiss);
  await converting(entry, 'ing-2');
  assert.equal(starts().length, 2);
  assert.equal(commands('media_upload_chunk').length, 1 + CHUNKS);
  assert.equal(whileSending.status, 'sending');
  assert.equal(whileSending.ingestionId, null, 'the first ingestion is forgotten');
  // Same upload, but the server can no longer answer from its cache.
  assert.deepEqual(starts()[1], { ...starts()[0], sha256: null });
  assert.equal(entry.error, null);

  ingestion('ing-2', { ok: true, created: false, jobId: 'job-1' });
  await until(() => !state.uploads.includes(entry), 'the provisional card to leave');
});

test('un cache_miss arrivé avant la réponse du shell renvoie aussi les octets', async () => {
  // The WebSocket can be faster than the answer of `media_upload_finish`.
  answers = [
    fromCache('ing-1', { beforeFinish: () => ingestion('ing-1', cacheMiss) }),
    fromBytes('ing-2'),
  ];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });

  await converting(entry, 'ing-2');
  assert.deepEqual(starts().map((payload) => payload.sha256), [DIGEST, null]);
});

test('un second cache_miss est un échec : le fichier n’est pas renvoyé en boucle', async () => {
  answers = [fromCache('ing-1'), fromBytes('ing-2')];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });
  await converting(entry, 'ing-1');
  ingestion('ing-1', cacheMiss);
  await converting(entry, 'ing-2');

  ingestion('ing-2', cacheMiss);
  await settle();
  assert.equal(entry.status, 'failed');
  assert.equal(starts().length, 2);
});

test('un autre échec d’un fichier en cache reste un échec', async () => {
  answers = [fromCache('ing-1')];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });
  await converting(entry, 'ing-1');

  ingestion('ing-1', { ok: false, error: { code: 'unsupported_media' } });
  await settle();
  assert.equal(entry.status, 'failed');
  assert.equal(entry.error, 'Format de fichier non pris en charge.');
  assert.equal(starts().length, 1);
});

test('Réessayer relance le même envoi', async () => {
  answers = [fromCache('ing-1'), fromCache('ing-2')];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });
  await converting(entry, 'ing-1');
  ingestion('ing-1', { ok: false, error: { code: 'unsupported_media' } });
  assert.equal(entry.status, 'failed');

  retryUpload(entry.id);
  await converting(entry, 'ing-2');
  assert.deepEqual(starts()[1], starts()[0]);

  ingestion('ing-2', { ok: true, created: true, itemId: 'item-1' });
  await until(() => !state.uploads.includes(entry), 'the provisional card to leave');
});

test('un cache_miss lu dans la liste des ingestions renvoie aussi les octets', async () => {
  answers = [fromCache('ing-1'), fromBytes('ing-2')];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });
  await converting(entry, 'ing-1');

  ingestionList = async () => [
    { ingestionId: 'ing-1', status: 'failed', error: { code: 'cache_miss' } },
  ];
  reconnect();
  await converting(entry, 'ing-2');
  assert.deepEqual(starts().map((payload) => payload.sha256), [DIGEST, null]);

  ingestion('ing-2', { ok: true, created: true, itemId: 'item-1' });
  await until(() => !state.uploads.includes(entry), 'the provisional card to leave');
});

test('une liste demandée avant le renvoi ne fait pas échouer le fichier renvoyé', async () => {
  answers = [fromCache('ing-1'), fromBytes('ing-2')];
  const entry = startFileUpload({ guildId: GUILD, file: file(), sha256: DIGEST });
  await converting(entry, 'ing-1');

  let release = null;
  ingestionList = () => new Promise((resolve) => {
    release = resolve;
  });
  reconnect();
  await until(() => release !== null, 'the ingestion list to be asked');
  ingestion('ing-1', cacheMiss);
  await converting(entry, 'ing-2');

  // This old list does not know the second ingestion.
  release([{ ingestionId: 'ing-1', status: 'failed', error: { code: 'cache_miss' } }]);
  await settle();
  assert.equal(entry.error, null);
  assert.equal(entry.status, 'converting');

  ingestion('ing-2', { ok: true, created: true, itemId: 'item-1' });
  await until(() => !state.uploads.includes(entry), 'the provisional card to leave');
});
