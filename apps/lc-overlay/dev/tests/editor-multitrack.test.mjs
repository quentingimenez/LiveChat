// Audio/video editor — the multitrack glue of av.js: the mixed preview and
// the files opened together.
//
// What this file protects:
//  - a montage of several sound lanes is decoded once per source, each clip
//    shows its source's waveform, and playing hands the sound to the mix
//    while the media element (picture only) is muted;
//  - a lane volume moves the mix's gain live;
//  - a montage of one sound lane is decoded for its waveform, but plays
//    through its media element as before (its edit's preview stays exact);
//  - files opened together reach the timeline without a board media, and the
//    editor refuses to save while their uploads are pending;
//  - the mix clock drives the playhead (the picture follows it), pausing stops
//    the mix, its master gain is the server's preview volume, a montage too
//    heavy to mix says so once, and a mix ready after the start takes over;
//  - a sound alone, or sounds on a single lane, too long to decode play from
//    the media element without any message (only their waveform is missing);
//    the message comes once a second lane makes the mix needed;
//  - what is decoded: every source from its URL, the board media too, never
//    an HTTP error page, and a board source whose signed URL expired from a
//    fresh one; a single video lane and a sound lane carrying a video are not
//    decoded; a sound under a video is mixed;
//  - which URLs are renewed: only a board source's (an uploaded file or a
//    media without a board card never asks the server, and a refused URL is
//    not read twice); an expiry is still caught after a clip change; a source
//    the mix already renewed takes the stage back from that URL; a board
//    media added to a files montage renews its URL too;
//  - the board picker: a media still being imported is listed but cannot be
//    picked yet (it says so), a media whose import failed is not offered;
//  - the stage notes (empty timeline, no clip under the playhead), the source
//    made when there is no board item, a muted edit or a GIF output silencing
//    the media element, and no Web Audio at all;
//  - openMontageFromFiles end to end: the title (given, or the first file's
//    name without its extension) and its renaming, unnamed lanes, the stage on
//    the first video, the save sent to the compose job then the editor closed,
//    a refused compose kept open, an unreadable first file, and closing the
//    editor (also while it loads) releasing what it holds;
//  - a montage made in the editor of a board media saved as a copy.
//
// av.js runs for real over the fake DOM of helpers/fake-editor-dom.mjs with a
// real montage timeline; Web Audio and fetch are stand-ins that record what
// the editor asks of them.

import assert from 'node:assert/strict';
import { after, test } from 'node:test';

import { MAX_SOURCES, addClip, addSource, createMontage, placeFileLanes } from '../../web/app/views/editor/montage-model.js';
import { state } from '../../web/app/core/state.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');
const { createAvEditor } = await import('../../web/app/views/editor/av.js');
const { previewVolume } = await import('../../web/app/core/sound.js');
const { editedTitle } = await import('../../web/app/core/editor-helpers.js');

after(() => dom.restore());

const SOURCE_URL = 'https://overlay.test/micro.flac';
const OTHER_URL = 'https://overlay.test/discord.flac';

// --- Web Audio and fetch stand-ins ------------------------------------------

let contexts = [];
let fetched = [];
// Every byte buffer handed to a decoder, in order.
let decodedInputs = [];
// When set, decoding waits for this promise (a slow decoder).
let decodeHold = null;
// Animation frames requested by the editor; `runFrames()` runs them once.
let frames = [];

function runFrames() {
  const pending = frames;
  frames = [];
  for (const callback of pending) {
    callback();
  }
}

class FakeAudioContext {
  constructor() {
    this.currentTime = 0;
    this.sampleRate = 48000;
    this.state = 'suspended';
    this.destination = { name: 'destination' };
    this.sources = [];
    contexts.push(this);
  }

  resume() {
    this.state = 'running';
    return Promise.resolve();
  }

  close() {
    this.state = 'closed';
    return Promise.resolve();
  }

  decodeAudioData(bytes) {
    decodedInputs.push(bytes);
    // Six seconds of a loud then quiet sound, at a low rate.
    const sampleRate = 1000;
    const data = new Float32Array(6 * sampleRate).map((_, index) => (index < 3000 ? 0.8 : 0.2));
    const buffer = {
      duration: 6,
      sampleRate,
      length: data.length,
      numberOfChannels: 1,
      getChannelData: () => data,
    };
    return decodeHold ? decodeHold.then(() => buffer) : Promise.resolve(buffer);
  }

  createGain() {
    const node = {
      gain: { value: 1, setValueAtTime() {}, linearRampToValueAtTime() {} },
      outputs: [],
      connect(target) {
        node.outputs.push(target);
      },
      disconnect() {
        node.outputs = [];
      },
    };
    return node;
  }

  createBufferSource() {
    const node = {
      buffer: null,
      playbackRate: { value: 1 },
      started: null,
      stopped: false,
      outputs: [],
      connect(target) {
        node.outputs.push(target);
      },
      disconnect() {
        node.outputs = [];
      },
      start(when, offset, duration) {
        node.started = { when, offset, duration };
      },
      stop() {
        node.stopped = true;
      },
    };
    this.sources.push(node);
    return node;
  }
}

function resetWorld() {
  dom.reset();
  state.activeGuildId = 'guild-1';
  state.uploads.length = 0;
  contexts = [];
  fetched = [];
  decodedInputs = [];
  decodeHold = null;
  frames = [];
  globalThis.requestAnimationFrame = (callback) => {
    frames.push(callback);
    return frames.length;
  };
  window.AudioContext = FakeAudioContext;
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    return { ok: true, arrayBuffer: async () => new ArrayBuffer(8) };
  };
}

async function flush() {
  for (let round = 0; round < 20; round += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

function sound(montage, itemId, mediaUrl) {
  const source = addSource(montage, { itemId, title: itemId, kind: 'audio', durationSec: 6, mediaUrl });
  assert.ok(source, `la source ${itemId} est ajoutée`);
  return source;
}

// Builds the real editor over a prebuilt montage. `lanes` sounds are placed
// at 0 s, each on its own lane.
async function editorWith({ lanes = 2, timelineOptions = {} } = {}) {
  resetWorld();
  const montage = createMontage();
  const urls = [SOURCE_URL, OTHER_URL];
  const placements = placeFileLanes(
    montage,
    urls.slice(0, lanes).map((url, index) => ({ name: `piste-${index}.flac`, label: index ? 'Discord' : 'Micro' })),
  );
  const clips = placements.map((placement, index) =>
    addClip(montage, {
      sourceId: sound(montage, `upload:${index}`, urls[index]).id,
      track: placement.track,
      layer: placement.layer,
      start: placement.start,
    }),
  );
  for (const url of urls) {
    dom.setMediaMetadata(url, { durationSec: 6, videoWidth: 0 });
  }
  let timeline = null;
  const editor = await createAvEditor({
    src: SOURCE_URL,
    kind: 'audio',
    durationHint: 6,
    title: 'Enregistrement',
    frame: dom.createFrame(),
    onChange: () => {},
    createTimeline: (options) => {
      const { initialSource, initialFiles, ...rest } = options;
      timeline = Object.assign(createMontageTimeline({ ...rest, montage, initialSource: null }), timelineOptions);
      return timeline;
    },
  });
  await flush();
  const media = dom.findCreated((node) => node.tagName === 'AUDIO');
  return { montage, clips, editor, timeline, media };
}

function play(editor) {
  assert.equal(editor.onKey({ key: ' ', target: {} }, false), true);
}

const started = (context) => context.sources.filter((node) => node.started && !node.stopped);

// --- Tests --------------------------------------------------------------------

test('plusieurs pistes son sont décodées une fois et montrent leur forme d’onde', async () => {
  const { clips, editor, timeline } = await editorWith();
  assert.deepEqual([...fetched].sort(), [OTHER_URL, SOURCE_URL].sort());
  assert.equal(contexts.length, 1, 'un seul contexte audio pour tout le mix');
  for (const clip of clips) {
    const node = timeline.element.querySelector(`[data-clip-id="${clip.id}"]`);
    assert.ok(node.querySelector('.montage-clip-wave'), `le clip ${clip.id} montre sa forme d’onde`);
  }
  editor.destroy();
  assert.equal(contexts[0].state, 'closed', 'fermer l’éditeur ferme le contexte audio');
});

test('lire un montage multipiste fait jouer le mix et coupe le son de l’élément média', async () => {
  const { clips, editor, media } = await editorWith();
  play(editor);
  await flush();
  const [context] = contexts;
  assert.deepEqual(
    started(context).map((node) => node.clipId).sort(),
    clips.map((clip) => clip.id).sort(),
    'chaque piste est programmée',
  );
  assert.equal(media.paused, false, 'l’image suit toujours');
  assert.equal(media.volume, 0, 'l’élément média ne double pas le son du mix');
  editor.destroy();
});

test('le volume d’une piste change le gain du mix en direct', async () => {
  const { clips, editor, timeline } = await editorWith();
  play(editor);
  await flush();
  const slider = timeline.element.querySelectorAll('.montage-lane-label.is-audio')[1].querySelector('.montage-lane-volume');
  slider.value = '50';
  slider.dispatch('input');
  const node = started(contexts[0]).find((source) => source.clipId === clips[1].id);
  assert.equal(node.outputs[0].gain.value, 0.5);
  assert.equal(started(contexts[0]).length, 2, 'la lecture n’est pas relancée');
  editor.destroy();
});

test('une seule piste son est décodée pour sa forme d’onde mais joue par l’élément média', async () => {
  const { clips, editor, timeline, media } = await editorWith({ lanes: 1 });
  assert.deepEqual(fetched, [SOURCE_URL]);
  const node = timeline.element.querySelector(`[data-clip-id="${clips[0].id}"]`);
  assert.ok(node.querySelector('.montage-clip-wave'));
  play(editor);
  await flush();
  assert.equal(started(contexts[0]).length, 0, 'le mix ne prend pas la lecture');
  assert.equal(media.paused, false);
  assert.ok(media.volume > 0, 'le son vient de l’élément média');
  editor.destroy();
});

test('des fichiers ouverts ensemble arrivent sans média du board, et l’enregistrement attend leurs envois', async () => {
  resetWorld();
  const files = [{ file: { name: 'micro.flac' }, label: 'Micro' }];
  let received = null;
  dom.setMediaMetadata(SOURCE_URL, { durationSec: 6, videoWidth: 0 });
  const editor = await createAvEditor({
    src: SOURCE_URL,
    kind: 'audio',
    durationHint: 6,
    title: 'Enregistrement',
    frame: dom.createFrame(),
    onChange: () => {},
    initialFiles: files,
    createTimeline: (options) => {
      received = options;
      const { initialFiles, ...rest } = options;
      return Object.assign(createMontageTimeline({ ...rest, montage: createMontage() }), { pendingImports: () => 2 });
    },
  });
  assert.equal(received.initialSource, null, 'aucun média du board n’est posé');
  assert.equal(received.initialFiles, files);
  assert.equal(editor.problem(), 'Envoi de 2 pistes en cours…');
  editor.destroy();
});

// --- av.js over a montage built by the test -------------------------------------

const VIDEO_URL = 'https://overlay.test/camera.mp4';

function video(montage, itemId, mediaUrl = VIDEO_URL) {
  const source = addSource(montage, { itemId, title: itemId, kind: 'video', durationSec: 6, mediaUrl });
  assert.ok(source, `la source ${itemId} est ajoutée`);
  return source;
}

// Builds the real editor over `montage` (already filled by the test), its
// stage playing `src`. Every source URL reports its metadata.
async function editorOver(montage, { kind = 'audio', src, boardItemId = null, renewMediaUrl = null } = {}) {
  for (const source of montage.sources) {
    dom.setMediaMetadata(
      source.mediaUrl,
      source.kind === 'video' ? { durationSec: 6, videoWidth: 640, videoHeight: 360 } : { durationSec: 6, videoWidth: 0 },
    );
  }
  if (!dom.mediaMetadata.has(src)) {
    dom.setMediaMetadata(src, { durationSec: 6, videoWidth: kind === 'video' ? 640 : 0, videoHeight: kind === 'video' ? 360 : 0 });
  }
  let timeline = null;
  const frame = dom.createFrame();
  const editor = await createAvEditor({
    src,
    kind,
    durationHint: 6,
    title: 'Enregistrement',
    frame,
    boardItemId,
    renewMediaUrl,
    onChange: () => {},
    createTimeline: (options) => {
      const { initialSource, initialFiles, ...rest } = options;
      timeline = createMontageTimeline({ ...rest, montage, initialSource: null });
      return timeline;
    },
  });
  await flush();
  const media = dom.findCreated((node) => node.tagName === (kind === 'video' ? 'VIDEO' : 'AUDIO'));
  return { editor, timeline, media, frame };
}

// The gain node every piece of the mix ends in, connected to the speakers.
function masterOf(context) {
  const [piece] = started(context);
  return piece.outputs[0].outputs[0];
}

test('l’horloge du mix fait avancer la tête de lecture et l’image la suit ; la pause coupe le mix', async () => {
  const { montage, editor, media } = await editorWith();
  play(editor);
  await flush();
  const [context] = contexts;
  assert.equal(started(context).length, 2);
  // The media element never moves on its own here: only the mix clock does.
  context.currentTime = 2;
  runFrames();
  await flush();
  assert.ok(montage.playhead > 1.5 && montage.playhead <= 2, `la tête suit le mix (${montage.playhead})`);
  assert.ok(Math.abs(media.currentTime - montage.playhead) < 0.06, 'l’image est ramenée sur l’horloge du mix');

  play(editor);
  await flush();
  assert.equal(started(context).length, 0, 'la pause arrête toutes les pistes du mix');
  editor.destroy();
});

test('le volume général du mix est celui de l’aperçu du serveur', async () => {
  const { editor } = await editorWith();
  play(editor);
  await flush();
  const master = masterOf(contexts[0]);
  assert.equal(master.outputs[0], contexts[0].destination);
  assert.equal(master.gain.value, previewVolume(state.activeGuildId));
  editor.destroy();
});

test('un montage trop long pour l’aperçu mixé le dit une fois, en erreur', async () => {
  resetWorld();
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  // Two twelve-minute tracks decode to more than the mix budget.
  placements.forEach((placement, index) => {
    const source = addSource(montage, {
      itemId: `upload:${index}`,
      title: `piste ${index}`,
      kind: 'audio',
      durationSec: 720,
      mediaUrl: [SOURCE_URL, OTHER_URL][index],
    });
    addClip(montage, { sourceId: source.id, track: placement.track, layer: placement.layer, start: 0 });
  });
  const { editor } = await editorOver(montage, { src: SOURCE_URL });
  const toasts = dom.toasts();
  assert.equal(toasts.length, 1);
  assert.equal(toasts[0].error, true);
  assert.match(toasts[0].message, /aperçu mixé/);
  assert.deepEqual(fetched, [], 'rien n’est décodé');
  editor.destroy();
});

// Longer than the mix budget on its own (about 17 min of stereo at 48 kHz).
const TOO_LONG_TO_MIX_SEC = 3900;

test('des sons sur une seule piste, trop longs pour l’aperçu mixé, s’ouvrent sans message', async () => {
  resetWorld();
  const montage = createMontage();
  const long = sound(montage, 'upload:0', SOURCE_URL);
  long.durationSec = TOO_LONG_TO_MIX_SEC;
  const short = sound(montage, 'upload:1', OTHER_URL);
  addClip(montage, { sourceId: long.id, track: 'audio', start: 0 });
  addClip(montage, { sourceId: short.id, track: 'audio', start: TOO_LONG_TO_MIX_SEC + 1 });
  const { editor, media } = await editorOver(montage, { src: SOURCE_URL });
  assert.deepEqual(dom.toasts(), [], 'aucun message : le son se lit par l’élément média');
  assert.deepEqual(fetched, [], 'rien n’est décodé');
  assert.equal(media.src, SOURCE_URL, 'le son est sur scène');
  editor.destroy();
});

test('le message vient, une fois, dès qu’une deuxième piste rend le mixage nécessaire', async () => {
  resetWorld();
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const [first, second] = placements;
  const long = sound(montage, 'upload:0', SOURCE_URL);
  long.durationSec = TOO_LONG_TO_MIX_SEC;
  const short = sound(montage, 'upload:1', OTHER_URL);
  addClip(montage, { sourceId: long.id, track: first.track, layer: first.layer, start: 0 });
  const tail = addClip(montage, { sourceId: short.id, track: first.track, layer: first.layer, start: TOO_LONG_TO_MIX_SEC + 1 });
  const { editor, timeline } = await editorOver(montage, { src: SOURCE_URL });
  assert.deepEqual(dom.toasts(), [], 'une seule piste : pas de message');

  // The short sound goes to the second lane: the two lanes must now be mixed.
  const moved = addClip(montage, { sourceId: short.id, track: second.track, layer: second.layer, start: 0 });
  montage.selectedClipId = tail.id;
  timeline.deleteSelected();
  await flush();
  const toasts = dom.toasts();
  assert.equal(toasts.length, 1, 'deux pistes à mixer, trop longues : le message');
  assert.equal(toasts[0].error, true);
  assert.match(toasts[0].message, /aperçu mixé/);
  assert.deepEqual(fetched, [], 'rien n’est décodé');

  // Said once: after its toast went away, the next change does not bring it
  // back (an identical toast still shown would only restart).
  document.getElementById('toasts').replaceChildren();
  montage.playhead = 3;
  montage.selectedClipId = moved.id;
  timeline.splitAtPlayhead();
  await flush();
  assert.equal(montage.clips.length, 4, 'les deux clips sous la tête de lecture sont coupés');
  assert.deepEqual(dom.toasts(), [], 'le message n’est pas répété');
  editor.destroy();
});

test('sans Web Audio, régler le volume d’une piste ne casse rien', async () => {
  resetWorld();
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  placements.forEach((placement, index) => {
    addClip(montage, {
      sourceId: sound(montage, `upload:${index}`, [SOURCE_URL, OTHER_URL][index]).id,
      track: placement.track,
      layer: placement.layer,
      start: 0,
    });
  });
  window.AudioContext = undefined;
  const { editor, timeline } = await editorOver(montage, { src: SOURCE_URL });
  const slider = timeline.element.querySelectorAll('.montage-lane-label.is-audio')[1].querySelector('.montage-lane-volume');
  slider.value = '50';
  slider.dispatch('input');
  assert.equal(montage.tracks.find((track) => track.kind === 'audio' && track.layer === 1).volume, 0.5);
  assert.deepEqual(fetched, []);
  editor.destroy();
});

// The board media is never read up front any more (it streams from its URL):
// the mix reads it from its address, in the background, like any source.
test('le média du board est décodé depuis son adresse, comme les autres sources', async () => {
  resetWorld();
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const board = addSource(montage, { itemId: 'item-1', title: 'Board', kind: 'audio', durationSec: 6, mediaUrl: SOURCE_URL });
  const other = sound(montage, 'upload:9', OTHER_URL);
  addClip(montage, { sourceId: board.id, track: 'audio', layer: placements[0].layer, start: 0 });
  addClip(montage, { sourceId: other.id, track: 'audio', layer: placements[1].layer, start: 0 });
  const { editor } = await editorOver(montage, { src: SOURCE_URL, boardItemId: 'item-1' });
  assert.deepEqual([...fetched].sort(), [OTHER_URL, SOURCE_URL].sort());
  assert.equal(decodedInputs.length, 2);
  editor.destroy();
});

test('une source du board dont l’adresse a expiré est décodée depuis une adresse fraîche', async () => {
  resetWorld();
  const RENEWED_URL = 'https://overlay.test/micro.flac?sig=renewed';
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    // The expired URL answers the server's refusal, a few bytes of JSON.
    return url === SOURCE_URL
      ? { ok: false, status: 410, arrayBuffer: async () => new ArrayBuffer(3) }
      : { ok: true, arrayBuffer: async () => new ArrayBuffer(8) };
  };
  const renewed = [];
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const board = addSource(montage, { itemId: 'item-1', title: 'Board', kind: 'audio', durationSec: 6, mediaUrl: SOURCE_URL });
  const other = sound(montage, 'upload:9', OTHER_URL);
  addClip(montage, { sourceId: board.id, track: 'audio', layer: placements[0].layer, start: 0 });
  addClip(montage, { sourceId: other.id, track: 'audio', layer: placements[1].layer, start: 0 });
  const { editor } = await editorOver(montage, {
    src: OTHER_URL,
    boardItemId: 'item-1',
    renewMediaUrl: async (itemId) => {
      renewed.push(itemId);
      return RENEWED_URL;
    },
  });
  assert.deepEqual(renewed, ['item-1'], 'seule la source du board demande une adresse fraîche');
  assert.deepEqual([...fetched].sort(), [OTHER_URL, RENEWED_URL, SOURCE_URL].sort());
  assert.deepEqual(decodedInputs.map((bytes) => bytes.byteLength), [8, 8], 'jamais la page d’erreur');
  assert.equal(board.mediaUrl, RENEWED_URL, 'la source garde l’adresse fraîche');
  editor.destroy();
});

test('passer sur un clip du board dont l’adresse a expiré le relit depuis une adresse fraîche', async () => {
  resetWorld();
  const RENEWED_URL = 'https://overlay.test/micro.flac?sig=renewed';
  const renewed = [];
  const montage = createMontage();
  const other = sound(montage, 'upload:9', OTHER_URL);
  const board = addSource(montage, { itemId: 'item-1', title: 'Board', kind: 'audio', durationSec: 6, mediaUrl: SOURCE_URL });
  addClip(montage, { sourceId: other.id, track: 'audio', start: 0 });
  const boardClip = addClip(montage, { sourceId: board.id, track: 'audio', start: 6 });
  assert.ok(boardClip, 'le clip du board suit l’autre sur la même piste');
  const { editor, timeline, media, frame } = await editorOver(montage, {
    src: OTHER_URL,
    boardItemId: 'item-1',
    renewMediaUrl: async (itemId) => {
      renewed.push(itemId);
      return RENEWED_URL;
    },
  });
  assert.equal(media.src, OTHER_URL, 'l’autre clip est sur scène');
  // The board URL expired while the other clip played; the server signs a
  // fresh one.
  dom.setMediaMetadata(SOURCE_URL, { error: true });
  dom.setMediaMetadata(RENEWED_URL, { durationSec: 6, videoWidth: 0 });

  timeline.element.querySelector(`[data-clip-id="${boardClip.id}"]`).click();
  await flush();

  assert.deepEqual(renewed, ['item-1'], 'une adresse fraîche est demandée pour le clip du board');
  assert.equal(media.src, RENEWED_URL, 'le clip du board est lu depuis l’adresse fraîche');
  assert.equal(board.mediaUrl, RENEWED_URL, 'la source garde l’adresse fraîche');
  assert.equal(frame.stage.querySelector('h2'), null, 'aucun « média illisible » sur scène');
  assert.equal(
    dom.toasts().filter((toast) => toast.error).length,
    0,
    'aucune erreur annoncée',
  );
  editor.destroy();
});

// The server's log of the reads of `url` by a media element: each load asks
// for it once. `ok: false` answers a refusal.
function servedMedia(url, { ok = true } = {}) {
  const reads = [];
  dom.setMediaMetadata(url, {
    durationSec: 6,
    videoWidth: 0,
    get error() {
      reads.push(url);
      return !ok;
    },
  });
  return reads;
}

function errorToasts() {
  return dom.toasts().filter((toast) => toast.error).map((toast) => toast.message);
}

// Records the item ids asked for a fresh URL, and answers `url`.
function renewalsTo(url) {
  const asked = [];
  const renewMediaUrl = async (itemId) => {
    asked.push(itemId);
    return url;
  };
  return { asked, renewMediaUrl };
}

test('une source envoyée qui ne se lit plus n’est pas redemandée au serveur : l’erreur est dite', async () => {
  resetWorld();
  const montage = createMontage();
  const upload = sound(montage, 'upload:9', OTHER_URL);
  addClip(montage, { sourceId: upload.id, track: 'audio', start: 0 });
  const renewals = renewalsTo('https://overlay.test/fresh.flac');
  const { editor, media } = await editorOver(montage, { src: OTHER_URL, renewMediaUrl: renewals.renewMediaUrl });
  const reads = servedMedia(OTHER_URL, { ok: false });
  media.dispatchEvent({ type: 'error' });
  await flush();
  assert.deepEqual(renewals.asked, [], 'un fichier envoyé n’a pas d’adresse que le serveur signe');
  assert.deepEqual(reads, [], 'l’adresse refusée n’est pas relue telle quelle');
  assert.deepEqual(errorToasts(), ['Impossible de lire ce média.']);
  editor.destroy();
});

test('un média ouvert sans carte du board ne demande jamais d’adresse fraîche', async () => {
  resetWorld();
  const SIGNED_URL = 'https://overlay.test/son.flac?sig=old';
  dom.setMediaMetadata(SIGNED_URL, { durationSec: 6, videoWidth: 0 });
  const renewals = renewalsTo('https://overlay.test/son.flac?sig=new');
  const editor = await createAvEditor({
    src: SIGNED_URL,
    kind: 'audio',
    durationHint: 6,
    title: 'Son',
    frame: dom.createFrame(),
    onChange: () => {},
    renewMediaUrl: renewals.renewMediaUrl,
  });
  await flush();
  const media = dom.findCreated((node) => node.tagName === 'AUDIO');
  media.dispatchEvent({ type: 'error' });
  await flush();
  assert.deepEqual(renewals.asked, []);
  assert.deepEqual(errorToasts(), ['Impossible de lire ce média.']);
  editor.destroy();
});

test('passer sur un clip envoyé illisible : son adresse est lue une fois, sans demande au serveur', async () => {
  resetWorld();
  const montage = createMontage();
  const first = sound(montage, 'upload:1', SOURCE_URL);
  const broken = sound(montage, 'upload:2', OTHER_URL);
  addClip(montage, { sourceId: first.id, track: 'audio', start: 0 });
  const brokenClip = addClip(montage, { sourceId: broken.id, track: 'audio', start: 6 });
  const renewals = renewalsTo('https://overlay.test/fresh.flac');
  const { editor, timeline } = await editorOver(montage, { src: SOURCE_URL, renewMediaUrl: renewals.renewMediaUrl });
  const reads = servedMedia(OTHER_URL, { ok: false });
  timeline.element.querySelector(`[data-clip-id="${brokenClip.id}"]`).click();
  await flush();
  assert.deepEqual(reads, [OTHER_URL], 'l’adresse refusée n’est lue qu’une fois');
  assert.deepEqual(renewals.asked, []);
  assert.deepEqual(errorToasts(), ['Impossible de lire ce média.']);
  editor.destroy();
});

test('après le passage sur un autre clip, une adresse qui expire est encore relue', async () => {
  resetWorld();
  const RENEWED_URL = 'https://overlay.test/micro.flac?sig=renewed';
  const montage = createMontage();
  const other = sound(montage, 'upload:9', OTHER_URL);
  const board = addSource(montage, { itemId: 'item-1', title: 'Board', kind: 'audio', durationSec: 6, mediaUrl: SOURCE_URL });
  addClip(montage, { sourceId: other.id, track: 'audio', start: 0 });
  const boardClip = addClip(montage, { sourceId: board.id, track: 'audio', start: 6 });
  const renewals = renewalsTo(RENEWED_URL);
  const { editor, timeline, media } = await editorOver(montage, {
    src: OTHER_URL,
    boardItemId: 'item-1',
    renewMediaUrl: renewals.renewMediaUrl,
  });
  timeline.element.querySelector(`[data-clip-id="${boardClip.id}"]`).click();
  await flush();
  assert.equal(media.src, SOURCE_URL, 'le clip du board est sur scène');
  // Later, its signed URL expires mid-read.
  dom.setMediaMetadata(RENEWED_URL, { durationSec: 6, videoWidth: 0 });
  media.dispatchEvent({ type: 'error' });
  await flush();
  assert.deepEqual(renewals.asked, ['item-1']);
  assert.equal(media.src, RENEWED_URL);
  assert.deepEqual(errorToasts(), []);
  editor.destroy();
});

test('une erreur du média quand aucun clip n’est sous la tête ne relit rien et ne dit rien', async () => {
  resetWorld();
  const montage = createMontage();
  const board = addSource(montage, { itemId: 'item-1', title: 'Board', kind: 'audio', durationSec: 6, mediaUrl: SOURCE_URL });
  // The clip starts at 2 s: the playhead, at 0 s, is over a gap.
  addClip(montage, { sourceId: board.id, track: 'audio', start: 2 });
  const renewals = renewalsTo('https://overlay.test/fresh.flac');
  const { editor, media } = await editorOver(montage, { src: SOURCE_URL, boardItemId: 'item-1', renewMediaUrl: renewals.renewMediaUrl });
  media.dispatchEvent({ type: 'error' });
  await flush();
  assert.deepEqual(renewals.asked, []);
  assert.equal(media.src, SOURCE_URL);
  assert.deepEqual(errorToasts(), []);
  editor.destroy();
});

test('une source dont le mix a déjà renouvelé l’adresse : l’image reprend depuis celle-ci, sans autre demande', async () => {
  resetWorld();
  const RENEWED_URL = 'https://overlay.test/micro.flac?sig=renewed';
  // The mix reads the board media once its URL has expired: the server
  // refuses it, the mix gets a fresh URL.
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    return url === SOURCE_URL
      ? { ok: false, status: 410, arrayBuffer: async () => new ArrayBuffer(3) }
      : { ok: true, arrayBuffer: async () => new ArrayBuffer(8) };
  };
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const board = addSource(montage, { itemId: 'item-1', title: 'Board', kind: 'audio', durationSec: 6, mediaUrl: SOURCE_URL });
  const other = sound(montage, 'upload:9', OTHER_URL);
  // The stage shows the clip of the last sound lane.
  addClip(montage, { sourceId: other.id, track: 'audio', layer: placements[0].layer, start: 0 });
  addClip(montage, { sourceId: board.id, track: 'audio', layer: placements[1].layer, start: 0 });
  const renewals = renewalsTo(RENEWED_URL);
  dom.setMediaMetadata(RENEWED_URL, { durationSec: 6, videoWidth: 0 });
  const { editor, media } = await editorOver(montage, {
    src: SOURCE_URL,
    boardItemId: 'item-1',
    renewMediaUrl: renewals.renewMediaUrl,
  });
  assert.equal(board.mediaUrl, RENEWED_URL, 'le mix a renouvelé l’adresse de la source');
  assert.equal(media.src, SOURCE_URL, 'l’élément lit encore l’ancienne adresse, déjà chargée');
  // A seek past what it buffered: the server refuses the old URL.
  media.dispatchEvent({ type: 'error' });
  await flush();
  assert.equal(media.src, RENEWED_URL, 'l’image reprend depuis l’adresse fraîche de la source');
  assert.deepEqual(renewals.asked, ['item-1'], 'seule la demande du mix a eu lieu');
  assert.deepEqual(errorToasts(), []);
  editor.destroy();
});

test('une source que le serveur refuse n’est jamais donnée au décodeur', async () => {
  resetWorld();
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    // An error page: three bytes that are not a sound.
    return url === OTHER_URL
      ? { ok: false, status: 404, arrayBuffer: async () => new ArrayBuffer(3) }
      : { ok: true, arrayBuffer: async () => new ArrayBuffer(8) };
  };
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const clips = placements.map((placement, index) =>
    addClip(montage, {
      sourceId: sound(montage, `upload:${index}`, [SOURCE_URL, OTHER_URL][index]).id,
      track: placement.track,
      layer: placement.layer,
      start: 0,
    }),
  );
  const { editor, timeline } = await editorOver(montage, { src: SOURCE_URL });
  assert.deepEqual(decodedInputs.map((bytes) => bytes.byteLength), [8]);
  const wave = (clip) => timeline.element.querySelector(`[data-clip-id="${clip.id}"]`).querySelector('.montage-clip-wave');
  assert.ok(wave(clips[0]), 'la source lisible a sa forme d’onde');
  assert.equal(wave(clips[1]), null, 'la source refusée n’en a pas');
  editor.destroy();
});

test('un son sous une vidéo fait jouer le mix des deux', async () => {
  resetWorld();
  const montage = createMontage();
  const picture = addClip(montage, { sourceId: video(montage, 'item-v').id, track: 'video' });
  const voice = addClip(montage, { sourceId: sound(montage, 'upload:1', SOURCE_URL).id, track: 'audio', start: 0 });
  const { editor } = await editorOver(montage, { kind: 'video', src: VIDEO_URL });
  assert.deepEqual([...fetched].sort(), [SOURCE_URL, VIDEO_URL].sort());
  play(editor);
  await flush();
  assert.deepEqual(
    started(contexts[0]).map((node) => node.clipId).sort(),
    [picture.id, voice.id].sort(),
    'le son de la vidéo et celui de la piste jouent ensemble',
  );
  editor.destroy();
});

test('une vidéo seule sur une piste n’est ni décodée ni mixée', async () => {
  resetWorld();
  const montage = createMontage();
  addClip(montage, { sourceId: video(montage, 'item-v').id, track: 'video' });
  const { editor, media } = await editorOver(montage, { kind: 'video', src: VIDEO_URL });
  assert.deepEqual(fetched, []);
  assert.equal(contexts.length, 0, 'aucun contexte audio n’est ouvert');
  play(editor);
  await flush();
  assert.ok(media.volume > 0, 'le son vient de l’élément média');
  editor.destroy();
});

test('une piste son qui porte aussi une vidéo n’est pas décodée pour sa forme d’onde', async () => {
  resetWorld();
  const montage = createMontage();
  addClip(montage, { sourceId: sound(montage, 'upload:1', SOURCE_URL).id, track: 'audio', start: 0 });
  addClip(montage, { sourceId: video(montage, 'item-v').id, track: 'audio', start: 6 });
  const { editor } = await editorOver(montage, { src: SOURCE_URL });
  assert.deepEqual(fetched, [], 'seul un montage de sons est décodé sans mix');
  editor.destroy();
});

test('un mix prêt après le début de la lecture prend le son dès qu’il est décodé', async () => {
  resetWorld();
  let release = null;
  decodeHold = new Promise((resolve) => {
    release = resolve;
  });
  const montage = createMontage();
  const placements = placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const clips = placements.map((placement, index) =>
    addClip(montage, {
      sourceId: sound(montage, `upload:${index}`, [SOURCE_URL, OTHER_URL][index]).id,
      track: placement.track,
      layer: placement.layer,
      start: 0,
    }),
  );
  const { editor, media } = await editorOver(montage, { src: SOURCE_URL });
  play(editor);
  await flush();
  assert.equal(started(contexts[0]).length, 0, 'le mix n’est pas encore prêt');
  assert.ok(media.volume > 0, 'en attendant, l’élément média joue le son');
  release();
  await flush();
  assert.deepEqual(started(contexts[0]).map((node) => node.clipId).sort(), clips.map((clip) => clip.id).sort());
  assert.equal(media.volume, 0, 'le mix a pris le son');
  editor.destroy();
});

test('un éditeur ouvert sans média du board en crée un à partir de son genre', async () => {
  const cases = [
    { kind: 'audio', boardItemId: null, title: '', itemId: 'edit:audio', name: 'Son' },
    { kind: 'video', boardItemId: null, title: '', itemId: 'edit:video', name: 'Vidéo' },
    { kind: 'audio', boardItemId: 'item-7', title: 'Concert', itemId: 'item-7', name: 'Concert' },
  ];
  for (const entry of cases) {
    resetWorld();
    const src = entry.kind === 'video' ? VIDEO_URL : SOURCE_URL;
    dom.setMediaMetadata(src, { durationSec: 6, videoWidth: entry.kind === 'video' ? 640 : 0, videoHeight: 360 });
    let timeline = null;
    const editor = await createAvEditor({
      src,
      kind: entry.kind,
      durationHint: 6,
      title: entry.title,
      boardItemId: entry.boardItemId,
      frame: dom.createFrame(),
      onChange: () => {},
      createTimeline: (options) => {
        timeline = createMontageTimeline(options);
        return timeline;
      },
    });
    const [source] = timeline.model.sources;
    assert.equal(source.itemId, entry.itemId, `${entry.kind} : la source porte ${entry.itemId}`);
    assert.equal(source.title, entry.name);
    assert.equal(source.mediaUrl, src);
    assert.equal(timeline.model.clips.length, 1);
    editor.destroy();
  }
});

test('la scène dit si la timeline est vide ou seulement sans clip sous la tête', async () => {
  resetWorld();
  const empty = createMontage();
  const first = await editorOver(empty, { src: SOURCE_URL });
  const note = () => dom.nodesByClass('av-empty').at(-1);
  assert.equal(note().hidden, false);
  assert.match(note().textContent, /La timeline est vide : ajoute un média/);
  assert.equal(first.editor.problem(), 'La timeline est vide.');
  first.editor.destroy();

  resetWorld();
  const gap = createMontage();
  addClip(gap, { sourceId: sound(gap, 'upload:1', SOURCE_URL).id, track: 'audio', start: 2 });
  const second = await editorOver(gap, { src: SOURCE_URL });
  assert.equal(note().hidden, false);
  assert.equal(note().textContent, 'Aucun clip sous la tête de lecture.');
  assert.equal(second.editor.problem(), null, 'un clip suffit pour enregistrer');
  second.editor.destroy();
});

test('un son muet ou une sortie GIF coupe le son de l’élément média', async () => {
  resetWorld();
  const montage = createMontage();
  addClip(montage, { sourceId: video(montage, 'item-v').id, track: 'video' });
  const { editor, media, frame } = await editorOver(montage, { kind: 'video', src: VIDEO_URL });
  const toggleRun = async () => {
    play(editor);
    await flush();
    const volume = media.volume;
    play(editor);
    await flush();
    return volume;
  };
  assert.ok((await toggleRun()) > 0, 'sans réglage, le son passe');

  const soundTool = frame.rail.querySelectorAll('button').find((node) => node.textContent === 'Son');
  soundTool.click();
  const muteSwitch = () =>
    frame.panel.querySelectorAll('label').find((node) => node.textContent === 'Retirer le son').querySelector('input');
  muteSwitch().checked = true;
  muteSwitch().dispatch('change');
  assert.equal(await toggleRun(), 0, 'le son retiré ne s’entend pas');

  muteSwitch().checked = false;
  muteSwitch().dispatch('change');
  assert.ok((await toggleRun()) > 0);
  const format = frame.extra.querySelector('select');
  format.value = 'gif';
  format.dispatch('change');
  assert.equal(await toggleRun(), 0, 'un GIF n’a pas de son');
  editor.destroy();
});

// --- openMontageFromFiles (editor/index.js) -----------------------------------

const { openMediaEditor, openMontageFromFiles } = await import('../../web/app/views/editor/index.js');
const { openEditorFrame } = await import('../../web/app/views/editor/frame.js');

// Local files: each object URL gets the file's metadata, and the upload queue
// never hears back, so the files stay pending.
let objectUrls = 0;
function localFiles(names) {
  URL.createObjectURL = (file) => {
    objectUrls += 1;
    const url = `blob:file-${objectUrls}`;
    dom.setMediaMetadata(url, { durationSec: 6, videoWidth: 0 });
    return url;
  };
  URL.revokeObjectURL = () => {};
  window.__TAURI_INTERNALS__.invoke = (command) =>
    command.startsWith('media_upload') ? new Promise(() => {}) : Promise.resolve({ ok: true });
  return names.map((name) => ({ name, type: '', size: 6, slice: () => new Blob([]) }));
}

function openedEditor() {
  return dom.document.getElementById('dialog-root').querySelector('.editor');
}

test('openMontageFromFiles ouvre un montage à pistes nommées et attend les envois', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const files = localFiles(['micro.flac', 'notes.txt', 'discord.flac', 'jeu.flac']);
  await openMontageFromFiles(files, { labels: ['Micro', 'Notes', 'Discord', 'Jeu'] });
  await flush();
  const editor = openedEditor();
  assert.ok(editor, 'l’éditeur est ouvert');
  assert.deepEqual(
    editor.querySelectorAll('.montage-lane-label.is-audio').map((node) => node.querySelector('.montage-track-label').textContent),
    ['Micro', 'Discord', 'Jeu'],
    'le fichier inutilisable est écarté, les autres gardent leur nom',
  );
  assert.equal(editor.querySelectorAll('.montage-clip').length, 0, 'aucun média du board n’est posé');
  assert.equal(editor.querySelector('.editor-status').textContent, 'Envoi de 3 pistes en cours…');
  const note = editor.querySelector('.av-empty');
  assert.equal(note.hidden, false);
  assert.equal(note.textContent, 'Envoi de 3 pistes en cours…', 'l’aperçu dit que les pistes arrivent, pas que la timeline est vide');
  const save = editor
    .querySelector('.editor-actions')
    .querySelectorAll('button')
    .find((node) => node.textContent.includes('Enregistrer'));
  assert.ok(save, 'le bouton d’enregistrement existe');
  assert.equal(save.disabled, true, 'enregistrer attend la fin des envois');
});

test('openMontageFromFiles refuse sans fichier utilisable ou sans droit d’ajout', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  await openMontageFromFiles(localFiles(['notes.txt']));
  assert.equal(openedEditor(), null);
  assert.deepEqual(dom.toasts(), [{ message: 'Choisis des fichiers vidéo ou audio.', error: true }]);

  resetWorld();
  state.info = { permissions: { addMedia: false } };
  await openMontageFromFiles(localFiles(['micro.flac']));
  assert.equal(openedEditor(), null);
  assert.equal(dom.toasts().length, 1);
  assert.equal(dom.toasts()[0].error, true);
  assert.match(dom.toasts()[0].message, /rôle/, 'le refus dit que c’est une question de rôle');
});

test('dans un montage de fichiers, un média ajouté du board relit son adresse expirée', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const files = localFiles(['micro.flac']);
  const LISTED_URL = 'https://overlay.test/board/item-5?sig=listed';
  const RENEWED_URL = 'https://overlay.test/board/item-5?sig=renewed';
  const listed = {
    id: 'item-5',
    title: 'Jingle',
    processing: false,
    mediaUrl: LISTED_URL,
    media: { kind: 'audio', mime: 'audio/mpeg', durationSec: 6 },
  };
  const itemReads = [];
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    const payload = (args && args.payload) || {};
    if (command.startsWith('media_upload')) {
      return new Promise(() => {});
    }
    if (command === 'guild_api' && payload.method === 'GET' && payload.path.startsWith('/overlay/media-board/items?')) {
      return { ok: true, status: 200, body: { items: [listed] } };
    }
    if (command === 'guild_api' && payload.method === 'GET' && payload.path === '/overlay/media-board/items/item-5') {
      itemReads.push(payload.path);
      return { ok: true, status: 200, body: { item: { ...listed, mediaUrl: RENEWED_URL } } };
    }
    return { ok: true, status: 200, body: {} };
  };
  // The URL of the listing expired before the media is placed.
  dom.setMediaMetadata(LISTED_URL, { error: true });
  dom.setMediaMetadata(RENEWED_URL, { durationSec: 6, videoWidth: 0 });
  await openMontageFromFiles(files, { labels: ['Micro'] });
  await flush();
  const editor = openedEditor();
  const root = dom.document.getElementById('dialog-root');
  const inner = editor.querySelector('.montage-inner');
  inner.dispatchEvent({ type: 'contextmenu', target: inner, clientX: 10, clientY: 10, preventDefault() {} });
  root.querySelector('.montage-menu').querySelectorAll('button').find((node) => node.textContent === 'Ajouter un média du board…').click();
  await flush();
  root.querySelector('.montage-board-picker').querySelector('.pick').click();
  await flush();
  assert.ok(editor.querySelector('.montage-clip'), 'le média du board est posé, à la durée de la liste');
  const stage = dom.findCreated((node) => node.tagName === 'AUDIO');
  assert.equal(stage.src, RENEWED_URL, 'le média du board est relu depuis l’adresse que le serveur signe à nouveau');
  assert.deepEqual(itemReads, ['/overlay/media-board/items/item-5']);
  assert.deepEqual(dom.toasts().filter((toast) => toast.error), []);
});

test('le choix d’un média du board : un média en import attend, un import échoué n’est pas proposé', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const files = localFiles(['micro.flac']);
  const audio = (id, title, extra) => ({
    id,
    title,
    processing: false,
    mediaUrl: `https://overlay.test/board/${id}?sig=listed`,
    media: { kind: 'audio', mime: 'audio/mpeg', durationSec: 6 },
    ...extra,
  });
  const listed = [
    audio('item-6', 'Live en cours', { processing: true }),
    audio('item-7', 'Lien mort', { failed: true }),
    audio('item-8', 'Capture', { media: { kind: 'image', mime: 'image/png' } }),
    audio('item-5', 'Jingle', {}),
  ];
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    const payload = (args && args.payload) || {};
    if (command.startsWith('media_upload')) {
      return new Promise(() => {});
    }
    if (command === 'guild_api' && payload.method === 'GET' && payload.path.startsWith('/overlay/media-board/items?')) {
      return { ok: true, status: 200, body: { items: listed } };
    }
    return { ok: true, status: 200, body: {} };
  };
  for (const item of listed) {
    dom.setMediaMetadata(item.mediaUrl, item.processing ? { error: true } : { durationSec: 6, videoWidth: 0 });
  }
  // The file is a little longer than the board says: the clip takes the
  // length read on the file.
  dom.setMediaMetadata(listed[3].mediaUrl, { durationSec: 7.5, videoWidth: 0 });
  await openMontageFromFiles(files, { labels: ['Micro'] });
  await flush();
  const editor = openedEditor();
  const root = dom.document.getElementById('dialog-root');
  const inner = editor.querySelector('.montage-inner');
  inner.dispatchEvent({ type: 'contextmenu', target: inner, clientX: 10, clientY: 10, preventDefault() {} });
  root.querySelector('.montage-menu').querySelectorAll('button').find((node) => node.textContent === 'Ajouter un média du board…').click();
  await flush();
  const picks = root.querySelector('.montage-board-picker').querySelectorAll('.pick');
  assert.deepEqual(
    picks.map((node) => node.querySelectorAll('span').map((span) => span.textContent)),
    [
      ['Live en cours', 'Import en cours'],
      ['Jingle', '0:06.0'],
    ],
    'le média en import est listé avec son état, l’import échoué et l’image ne sont pas proposés',
  );
  const [importing, ready] = picks;
  assert.equal(importing.disabled, true, 'un média en import ne se choisit pas encore');
  assert.equal(ready.disabled, false);
  importing.click();
  await flush();
  assert.equal(editor.querySelectorAll('.montage-clip').length, 0, 'rien n’est posé depuis un média en import');
  assert.ok(root.querySelector('.montage-board-picker'), 'la liste reste ouverte');
  assert.deepEqual(dom.toasts().filter((toast) => toast.error), [], 'aucune erreur de lecture');
  ready.click();
  await flush();
  const clips = editor.querySelectorAll('.montage-clip');
  assert.equal(clips.length, 1, 'le média prêt est posé');
  assert.match(clips[0].querySelector('.montage-clip-meta').textContent, /· 7,5 s$/, 'le clip a la durée du fichier');
});

// Opens the board picker of a montage whose board lists `items`.
// `listing()`, when given, answers the board list read by the picker (a
// slow or failing server); `request()` asks for the list without waiting.
async function openBoardPickerWith(items, { listing = null } = {}) {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const files = localFiles(['micro.flac']);
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    const payload = (args && args.payload) || {};
    if (command.startsWith('media_upload')) {
      return new Promise(() => {});
    }
    if (command === 'guild_api' && payload.method === 'GET' && payload.path.startsWith('/overlay/media-board/items?')) {
      return listing ? listing() : { ok: true, status: 200, body: { items } };
    }
    return { ok: true, status: 200, body: {} };
  };
  for (const item of items) {
    dom.setMediaMetadata(item.mediaUrl, { durationSec: 6, videoWidth: 0 });
  }
  await openMontageFromFiles(files, { labels: ['Micro'] });
  await flush();
  const editor = openedEditor();
  const root = dom.document.getElementById('dialog-root');
  const request = () => askForBoardList(editor);
  const open = async () => {
    request();
    await flush();
    return root.querySelector('.montage-board-picker');
  };
  return { editor, open, request };
}

function openTimelineMenu(editor) {
  const inner = editor.querySelector('.montage-inner');
  inner.dispatchEvent({ type: 'contextmenu', target: inner, clientX: 10, clientY: 10, preventDefault() {} });
  return dom.document.getElementById('dialog-root').querySelector('.montage-menu');
}

function askForBoardList(editor) {
  openTimelineMenu(editor)
    .querySelectorAll('button')
    .find((node) => node.textContent === 'Ajouter un média du board…')
    .click();
}

// A key, as the document hears it (the bus of `documentEventBus` carries it
// to the editor's frame).
function pressKey(key) {
  dom.document.dispatchEvent({ type: 'keydown', key, target: null, preventDefault() {}, stopPropagation() {} });
}

function pressEscape() {
  pressKey('Escape');
}

// The editor of a board media, untouched: closing it loses nothing.
async function openBoardMediaEditor({ listing }) {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    return { ok: true, arrayBuffer: async () => new ArrayBuffer(8) };
  };
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    const payload = (args && args.payload) || {};
    if (command === 'guild_api' && payload.method === 'GET' && payload.path.startsWith('/overlay/media-board/items?')) {
      return listing();
    }
    return { ok: true, status: 200, body: {} };
  };
  const item = {
    id: 'item-1',
    title: 'Concert',
    mediaUrl: 'https://overlay.test/concert.flac',
    media: { kind: 'audio', durationSec: 6, mime: 'audio/flac' },
    canEdit: false,
  };
  await openMediaEditor(item, 'Concert');
  await flush();
  return openedEditor();
}

function closeEditor(editor) {
  editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer l’éditeur').click();
  editor.querySelectorAll('button').find((node) => node.textContent === 'Abandonner').click();
}

function gate() {
  let open;
  const opened = new Promise((resolve) => {
    open = resolve;
  });
  return { opened, open };
}

function boardAudio(id, title, extra) {
  return {
    id,
    title,
    processing: false,
    mediaUrl: `https://overlay.test/board/${id}?sig=listed`,
    media: { kind: 'audio', mime: 'audio/mpeg', durationSec: 6 },
    ...extra,
  };
}

// The fake document drops its listeners: a minimal event bus for the board's
// `livechat:items` announcement, put back after the test.
function documentEventBus() {
  const document = dom.document;
  const saved = [document.addEventListener, document.removeEventListener, document.dispatchEvent];
  const listeners = new Map();
  const capture = (options) => options === true || Boolean(options && options.capture);
  document.addEventListener = (type, listener, options) => {
    listeners.set(type, [...(listeners.get(type) || []), { listener, capture: capture(options) }]);
  };
  // Like the DOM: a listener goes away only with the capture flag it came with.
  document.removeEventListener = (type, listener, options) => {
    const kept = (entry) => entry.listener !== listener || entry.capture !== capture(options);
    listeners.set(type, (listeners.get(type) || []).filter(kept));
  };
  document.dispatchEvent = (event) => {
    for (const { listener } of [...(listeners.get(event.type) || [])]) {
      listener(event);
    }
    return true;
  };
  return {
    count: (type) => (listeners.get(type) || []).length,
    restore() {
      [document.addEventListener, document.removeEventListener, document.dispatchEvent] = saved;
    },
  };
}

// The list is read when it opens, then follows each announcement of the
// board list (`livechat:items`): an import that ends becomes pickable, with
// the file the server now signs; a media imported again waits; one that
// failed, or gone from the whole list, leaves. A first page says nothing of
// the items it lacks, nor another server's board of this one; closed, the
// list stops listening.
test('un import qui finit pendant que la liste est ouverte devient choisissable', async () => {
  const bus = documentEventBus();
  const complete = state.itemsComplete;
  try {
    const live = boardAudio('item-6', 'Live en cours', { processing: true });
    const other = boardAudio('item-9', 'Autre live', { processing: true });
    const jingle = boardAudio('item-5', 'Jingle', {});
    const { editor, open } = await openBoardPickerWith([live, other, jingle]);
    const picker = await open();
    const rows = () =>
      picker.querySelectorAll('.pick').map((node) => [...node.querySelectorAll('span').map((span) => span.textContent), node.disabled]);
    assert.deepEqual(rows(), [
      ['Live en cours', 'Import en cours', true],
      ['Autre live', 'Import en cours', true],
      ['Jingle', '0:06.0', false],
    ]);
    assert.equal(bus.count('livechat:items'), 1, 'la liste ouverte suit le board');

    const ready = {
      ...live,
      processing: false,
      mediaUrl: 'https://overlay.test/board/item-6?sig=ready',
      media: { ...live.media, durationSec: 9 },
    };
    dom.setMediaMetadata(ready.mediaUrl, { durationSec: 9, videoWidth: 0 });
    state.activeGuildId = 'guild-2';
    state.items = [ready];
    dom.document.dispatchEvent({ type: 'livechat:items' });
    await flush();
    assert.equal(rows()[0][2], true, 'le board d’un autre serveur ne change rien');

    state.activeGuildId = 'guild-1';
    state.itemsComplete = false;
    state.items = [live, other];
    dom.document.dispatchEvent({ type: 'livechat:items' });
    await flush();
    assert.deepEqual(
      rows(),
      [
        ['Live en cours', 'Import en cours', true],
        ['Autre live', 'Import en cours', true],
        ['Jingle', '0:06.0', false],
      ],
      'un import encore en cours reste grisé, un média hors de la première page reste',
    );

    state.items = [ready, { ...other, processing: false, failed: true }, { ...jingle, processing: true }];
    dom.document.dispatchEvent({ type: 'livechat:items' });
    await flush();
    assert.deepEqual(
      rows(),
      [
        ['Live en cours', '0:09.0', false],
        ['Jingle', 'Import en cours', true],
      ],
      'l’import échoué part, le média importé à nouveau attend',
    );
    const root = dom.document.getElementById('dialog-root');
    assert.equal(root.querySelector('.montage-board-picker'), picker, 'la liste reste ouverte');

    state.itemsComplete = true;
    state.items = [ready];
    dom.document.dispatchEvent({ type: 'livechat:items' });
    await flush();
    assert.deepEqual(rows(), [['Live en cours', '0:09.0', false]], 'absent de la liste complète, le média part');
    assert.equal(root.querySelector('.montage-board-picker'), picker, 'la liste reste ouverte');
    assert.deepEqual(dom.toasts().filter((toast) => toast.error), [], 'sans message d’erreur');
    picker.querySelector('.pick').click();
    await flush();
    const clips = editor.querySelectorAll('.montage-clip');
    assert.equal(clips.length, 1, 'le média devenu prêt est posé');
    assert.match(clips[0].querySelector('.montage-clip-meta').textContent, /· 9,0 s$/, 'avec le fichier signé de sa fin d’import');
    assert.equal(bus.count('livechat:items'), 0, 'fermée, la liste ne suit plus le board');
  } finally {
    bus.restore();
    state.items = [];
    state.itemsComplete = complete;
  }
});

test('la liste se ferme quand son dernier import échoue, ou avec l’éditeur', async () => {
  const bus = documentEventBus();
  try {
    const live = boardAudio('item-6', 'Live en cours', { processing: true });
    const { editor, open } = await openBoardPickerWith([live]);
    const root = dom.document.getElementById('dialog-root');
    await open();
    state.items = [{ ...live, processing: false, failed: true }];
    dom.document.dispatchEvent({ type: 'livechat:items' });
    await flush();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'plus rien à proposer : la liste se ferme');
    assert.deepEqual(
      dom.toasts().filter((toast) => toast.error).map((toast) => toast.message),
      ['Aucun média vidéo ou audio utilisable sur le board.'],
    );
    assert.equal(bus.count('livechat:items'), 0, 'fermée, la liste ne suit plus le board');

    assert.ok(await open(), 'la liste se rouvre');
    assert.equal(bus.count('livechat:items'), 1);
    closeEditor(editor);
    await flush();
    assert.equal(openedEditor(), null);
    assert.equal(root.querySelector('.montage-board-picker'), null, 'l’éditeur fermé emporte sa liste');
    assert.equal(bus.count('livechat:items'), 0, 'et elle ne suit plus le board');
  } finally {
    bus.restore();
    state.items = [];
  }
});

// The timeline's menu listens to the document while it is open (a click
// outside or Escape closes it): once an action is chosen, nothing of it
// listens any more.
test('le menu de la timeline ne laisse aucun écouteur une fois l’action choisie', async () => {
  const bus = documentEventBus();
  try {
    const { editor, open } = await openBoardPickerWith([boardAudio('item-5', 'Jingle', {})]);
    const counts = () => ({ pointerdown: bus.count('pointerdown'), keydown: bus.count('keydown') });
    const before = counts();
    // Escape reaches the menu and the list through the editor's frame: they
    // listen to no key of their own.
    assert.ok(openTimelineMenu(editor));
    assert.deepEqual(counts(), { ...before, pointerdown: before.pointerdown + 1 }, 'le menu ouvert attend un clic à côté');
    pressEscape();
    assert.deepEqual(counts(), before, 'fermé par Échap, plus rien');
    const picker = await open();
    assert.deepEqual(counts(), before, 'l’action choisie, plus rien');
    picker.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer').click();
    assert.deepEqual(counts(), before, 'la liste fermée, plus rien');
  } finally {
    bus.restore();
  }
});

// The menu stays reachable while the list is open: asked again, the list
// replaces the one on screen instead of stacking on it, and of two requests
// in flight only the last one shows. The editor closed, nothing is left.
test('demandée à nouveau, la liste remplace la première au lieu de s’empiler', async () => {
  const bus = documentEventBus();
  try {
    const jingle = boardAudio('item-5', 'Jingle', {});
    let slow = null;
    const { editor, open, request } = await openBoardPickerWith([jingle], {
      listing: async () => {
        if (slow) {
          await slow.opened;
        }
        return { ok: true, status: 200, body: { items: [jingle] } };
      },
    });
    const root = dom.document.getElementById('dialog-root');
    const pickers = () => root.querySelectorAll('.montage-board-picker');
    const keys = bus.count('keydown');
    const first = await open();
    const second = await open();
    assert.notEqual(second, first);
    assert.equal(pickers().length, 1, 'une seule liste à l’écran');
    assert.equal(pickers()[0], second, 'la dernière demandée');
    assert.equal(bus.count('keydown'), keys, 'la liste n’écoute pas le clavier');
    assert.equal(bus.count('livechat:items'), 1, 'une seule liste suit le board');

    slow = gate();
    request();
    request();
    await flush();
    assert.equal(pickers().length, 0, 'redemandée, l’ancienne liste se ferme');
    slow.open();
    await flush();
    assert.equal(pickers().length, 1, 'deux demandes en vol, une seule liste');
    assert.equal(bus.count('keydown'), keys);
    assert.equal(bus.count('livechat:items'), 1);

    closeEditor(editor);
    await flush();
    assert.equal(openedEditor(), null);
    assert.equal(pickers().length, 0, 'l’éditeur fermé ne laisse aucune liste');
    assert.equal(bus.count('livechat:items'), 0);
  } finally {
    bus.restore();
  }
});

// Escape closes the layer on top only, one per press: the timeline's menu,
// then the board list; then the edited editor asks before closing, and the
// next press takes the question away.
test('Échap ferme la couche du dessus : le menu, la liste, puis l’éditeur demande', async () => {
  const bus = documentEventBus();
  try {
    const jingle = boardAudio('item-5', 'Jingle', {});
    let slow = null;
    const { editor, open, request } = await openBoardPickerWith([jingle], {
      listing: async () => {
        if (slow) {
          await slow.opened;
        }
        return { ok: true, status: 200, body: { items: [jingle] } };
      },
    });
    const root = dom.document.getElementById('dialog-root');
    const veil = editor.querySelector('.editor-veil');
    assert.ok(openTimelineMenu(editor));
    pressKey('ArrowRight');
    assert.ok(root.querySelector('.montage-menu'), 'une autre touche laisse le menu');
    pressEscape();
    assert.equal(root.querySelector('.montage-menu'), null, 'le menu se ferme');
    assert.ok(openedEditor(), 'l’éditeur reste ouvert');
    assert.equal(veil.hidden, true, 'sans rien demander');

    slow = gate();
    request();
    await flush();
    pressKey('ArrowRight');
    slow.open();
    await flush();
    assert.ok(root.querySelector('.montage-board-picker'), 'une autre touche n’annule pas la liste');
    pressKey('ArrowRight');
    assert.ok(root.querySelector('.montage-board-picker'), 'ni ne la ferme');
    slow = null;
    assert.ok(await open());
    pressEscape();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'la liste se ferme');
    assert.ok(openedEditor());
    assert.equal(veil.hidden, true);
    assert.equal(bus.count('livechat:items'), 0);

    pressEscape();
    assert.equal(veil.hidden, false, 'l’éditeur modifié demande avant de fermer');
    assert.match(veil.textContent, /Abandonner les modifications/);
    pressEscape();
    assert.equal(veil.hidden, true, 'Échap retire la question');
    assert.ok(openedEditor());
  } finally {
    bus.restore();
  }
});

// The menu can open over the board list: it is then on top, and Escape
// closes it first; the list stays for the next press.
test('le menu ouvert sur la liste se ferme avant elle', async () => {
  const bus = documentEventBus();
  try {
    const { editor, open } = await openBoardPickerWith([boardAudio('item-5', 'Jingle', {})]);
    const root = dom.document.getElementById('dialog-root');
    assert.ok(await open());
    assert.ok(openTimelineMenu(editor));
    pressEscape();
    assert.equal(root.querySelector('.montage-menu'), null, 'le menu, au-dessus, se ferme');
    assert.ok(root.querySelector('.montage-board-picker'), 'la liste reste');
    pressEscape();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'puis la liste');
    assert.ok(openedEditor());
    assert.equal(editor.querySelector('.editor-veil').hidden, true);
  } finally {
    bus.restore();
  }
});

// An untouched editor closes on Escape at once: the menu and the list over
// it still close first, one per press. Asked while the list loads, Escape
// closes the editor and nothing opens afterwards.
test('éditeur intact : Échap ferme le menu, la liste, puis l’éditeur, sans rien rouvrir', async () => {
  const bus = documentEventBus();
  try {
    let slow = null;
    const listing = async () => {
      if (slow) {
        await slow.opened;
      }
      return { ok: true, status: 200, body: { items: [boardAudio('item-5', 'Jingle', {})] } };
    };
    const editor = await openBoardMediaEditor({ listing });
    const root = dom.document.getElementById('dialog-root');
    assert.ok(openTimelineMenu(editor));
    pressEscape();
    assert.equal(root.querySelector('.montage-menu'), null);
    assert.ok(openedEditor(), 'le menu fermé, l’éditeur reste');
    askForBoardList(editor);
    await flush();
    assert.ok(root.querySelector('.montage-board-picker'));
    pressEscape();
    assert.equal(root.querySelector('.montage-board-picker'), null);
    assert.ok(openedEditor(), 'la liste fermée, l’éditeur reste');

    slow = gate();
    askForBoardList(editor);
    await flush();
    pressEscape();
    await flush();
    assert.equal(openedEditor(), null, 'rien à perdre : l’éditeur se ferme');
    slow.open();
    await flush();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'aucune liste après lui');
    assert.equal(bus.count('livechat:items'), 0);
    assert.deepEqual(errorToasts(), []);
  } finally {
    bus.restore();
  }
});

// Escape pressed while the board list loads cancels it, even when the key
// goes to something else on screen (here, the range being selected).
test('Échap pendant la lecture du board l’annule, même pris par une sélection', async () => {
  const bus = documentEventBus();
  try {
    const jingle = boardAudio('item-5', 'Jingle', {});
    const slow = gate();
    const { editor, request } = await openBoardPickerWith([jingle], {
      listing: async () => {
        await slow.opened;
        return { ok: true, status: 200, body: { items: [jingle] } };
      },
    });
    const root = dom.document.getElementById('dialog-root');
    const veil = editor.querySelector('.editor-veil');
    pressKey('i');
    await flush();
    request();
    await flush();
    pressEscape();
    await flush();
    assert.equal(veil.hidden, true, 'Échap est pris par la sélection : rien n’est demandé');
    assert.ok(openedEditor());
    slow.open();
    await flush();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'la liste ne s’ouvre plus');
    assert.equal(bus.count('livechat:items'), 0);
  } finally {
    bus.restore();
  }
});

// The question asked before closing an edited editor stays on top: a list
// still loading when it shows, by Escape or by the close button, never opens,
// not even once the editing goes on; a list already open closes under it.
test('la question avant de fermer reste au-dessus : aucune liste ne s’ouvre sur elle', async () => {
  const bus = documentEventBus();
  try {
    const jingle = boardAudio('item-5', 'Jingle', {});
    let slow = null;
    const { editor, open, request } = await openBoardPickerWith([jingle], {
      listing: async () => {
        if (slow) {
          await slow.opened;
        }
        return { ok: true, status: 200, body: { items: [jingle] } };
      },
    });
    const root = dom.document.getElementById('dialog-root');
    const veil = editor.querySelector('.editor-veil');
    const closeButton = () => editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer l’éditeur').click();
    const goOn = () => veil.querySelectorAll('button').find((node) => node.textContent === 'Continuer l’édition').click();
    for (const [name, ask] of [
      ['Échap', pressEscape],
      ['le bouton Fermer', closeButton],
    ]) {
      slow = gate();
      request();
      await flush();
      ask();
      assert.equal(veil.hidden, false, `${name} : la question s’affiche`);
      slow.open();
      await flush();
      assert.equal(root.querySelector('.montage-board-picker'), null, `${name} : aucune liste par-dessus`);
      assert.equal(bus.count('livechat:items'), 0, `${name} : rien n’écoute le board`);
      goOn();
      await flush();
      assert.equal(veil.hidden, true);
      assert.equal(root.querySelector('.montage-board-picker'), null, `${name} : ni après`);
      assert.ok(openedEditor());
    }
    slow = null;
    assert.ok(await open());
    closeButton();
    assert.equal(veil.hidden, false);
    assert.equal(root.querySelector('.montage-board-picker'), null, 'la liste ouverte se ferme sous la question');
    assert.equal(bus.count('livechat:items'), 0);
    goOn();
    assert.ok(openTimelineMenu(editor));
    closeButton();
    assert.equal(root.querySelector('.montage-menu'), null, 'le menu aussi');
  } finally {
    bus.restore();
  }
});

// Whatever covers the editor (a question, a busy message) comes on top of it:
// what the editor opened over itself closes first. An editor without such
// layers (the image editor) is covered as before.
test('un voile sur l’éditeur ferme d’abord ce que l’éditeur a ouvert au-dessus', () => {
  resetWorld();
  const frame = openEditorFrame({ title: 'Concert' });
  let closed = 0;
  const editor = { isDirty: () => true, canUndo: () => false, canRedo: () => false };
  frame.setEditor({ ...editor, closeLayers: () => (closed += 1) });
  frame.setBusy('Enregistrement de la taille…');
  assert.equal(closed, 1, 'le message d’attente');
  const veil = dom.document.getElementById('dialog-root').querySelector('.editor-veil');
  assert.equal(veil.hidden, false);
  assert.equal(veil.querySelector('.editor-confirm').textContent, 'Enregistrement de la taille…');
  frame.setBusy(null);
  assert.equal(closed, 1, 'retiré, il ne ferme rien');
  frame.confirm({ title: 'Remplacer', text: 'Écrase le média.', confirmLabel: 'Remplacer' }, () => {});
  assert.equal(closed, 2, 'une question');
  frame.requestClose();
  assert.equal(closed, 3, 'la question avant de fermer');
  frame.setEditor(editor);
  frame.setBusy('Préparation de l’image…');
  frame.requestClose();
  frame.close();
  assert.equal(closed, 3);
});

// A board list that cannot be read says why, or that the board could not be
// loaded when the error has no words; no list opens.
test('une liste du board illisible le dit, sans s’ouvrir', async () => {
  for (const [message, said] of [
    ['Le serveur est injoignable.', 'Le serveur est injoignable.'],
    ['', 'Impossible de charger le board.'],
  ]) {
    const { open } = await openBoardPickerWith([], {
      listing: async () => {
        throw new Error(message);
      },
    });
    assert.equal(await open(), null, 'aucune liste');
    assert.deepEqual(errorToasts(), [said]);
  }
});

// Closed while the board list loads (a slow server): once the answer comes,
// the editor creates nothing more, neither a list nor a message, whatever
// the answer.
test('fermé pendant la lecture du board, l’éditeur n’ouvre plus rien', async () => {
  const bus = documentEventBus();
  try {
    const jingle = boardAudio('item-5', 'Jingle', {});
    const answers = [
      ['une liste', { ok: true, status: 200, body: { items: [jingle] } }],
      ['un board vide', { ok: true, status: 200, body: { items: [] } }],
      ['une erreur', { ok: false, status: 500, body: { error: 'internal' } }],
    ];
    for (const [name, answer] of answers) {
      const slow = gate();
      const { editor, request } = await openBoardPickerWith([jingle], {
        listing: async () => {
          await slow.opened;
          return answer;
        },
      });
      request();
      await flush();
      closeEditor(editor);
      await flush();
      assert.equal(openedEditor(), null);
      slow.open();
      await flush();
      const root = dom.document.getElementById('dialog-root');
      assert.equal(root.querySelector('.montage-board-picker'), null, `${name} : aucune liste`);
      assert.equal(bus.count('livechat:items'), 0, `${name} : rien n’écoute le board`);
      assert.deepEqual(errorToasts(), [], `${name} : aucun message`);
    }
  } finally {
    bus.restore();
  }
});

test('un board sans média utilisable ne propose rien et le dit', async () => {
  const { open } = await openBoardPickerWith([
    boardAudio('item-7', 'Lien mort', { failed: true }),
    boardAudio('item-8', 'Capture', { media: { kind: 'image', mime: 'image/png' } }),
  ]);
  assert.equal(await open(), null, 'aucune liste ne s’ouvre');
  assert.deepEqual(
    dom.toasts().filter((toast) => toast.error).map((toast) => toast.message),
    ['Aucun média vidéo ou audio utilisable sur le board.'],
  );
});

test('un média du board lu après la fermeture de l’éditeur n’y est pas posé', async () => {
  const jingle = boardAudio('item-5', 'Jingle', {});
  const { editor, open } = await openBoardPickerWith([jingle]);
  let release;
  dom.setMediaMetadata(jingle.mediaUrl, { durationSec: 6, videoWidth: 0, hold: new Promise((resolve) => (release = resolve)) });
  (await open()).querySelector('.pick').click();
  await flush();
  // The timeline leaves the editor when it closes: kept here to look into it.
  const timeline = editor.querySelector('.montage-tl');
  editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer l’éditeur').click();
  editor.querySelectorAll('button').find((node) => node.textContent === 'Abandonner').click();
  await flush();
  assert.equal(openedEditor(), null, 'l’éditeur est fermé pendant la lecture du fichier');
  release();
  await flush();
  assert.equal(timeline.querySelectorAll('.montage-clip').length, 0, 'rien n’est posé dans un éditeur fermé');
  assert.deepEqual(dom.toasts(), []);
});

test('un média du board choisi au-delà de la limite de médias n’est pas posé', async () => {
  const { editor, open } = await openBoardPickerWith([boardAudio('item-5', 'Jingle', {})]);
  let picks = 0;
  while (dom.toasts().length === 0 && picks <= MAX_SOURCES) {
    (await open()).querySelector('.pick').click();
    await flush();
    picks += 1;
  }
  assert.deepEqual(
    dom.toasts().map((toast) => [toast.message, toast.error]),
    [[`Un montage est limité à ${MAX_SOURCES} médias.`, true]],
  );
  assert.equal(picks, MAX_SOURCES + 1, 'chaque choix avant la limite est posé');
  assert.equal(editor.querySelectorAll('.montage-clip').length, MAX_SOURCES);
});

// --- from the files to the board -------------------------------------------------

// Local files whose uploads the stand-in server accepts, one temporary source
// per file. `meta` overrides a file's metadata by name; `holdFirst` keeps the
// first object URL (the stage file) loading until it settles. The server
// records every compose request; `compose(body)` gives its answer.
function filesWithServer(names, { meta = {}, holdFirst = null, compose = null } = {}) {
  const server = { composes: [], revoked: [], urlNames: new Map() };
  let urls = 0;
  URL.createObjectURL = (file) => {
    urls += 1;
    const url = `blob:local-${urls}`;
    const isVideo = /\.mp4$/.test(file.name);
    dom.setMediaMetadata(url, {
      durationSec: 6,
      videoWidth: isVideo ? 640 : 0,
      videoHeight: isVideo ? 360 : 0,
      ...(urls === 1 && holdFirst ? { hold: holdFirst } : {}),
      ...(meta[file.name] || {}),
    });
    server.urlNames.set(url, file.name);
    return url;
  };
  URL.revokeObjectURL = (url) => {
    server.revoked.push(url);
  };
  let uploads = 0;
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    if (command === 'media_upload_start') {
      uploads += 1;
      return { uploadId: `upload-${uploads}` };
    }
    if (command === 'media_upload_chunk') {
      return null;
    }
    if (command === 'media_upload_finish') {
      return { ok: true, status: 201, body: { sourceId: `src-${args.payload.uploadId}` } };
    }
    if (command === 'guild_api' && args.payload.path === '/overlay/media-board/compose') {
      server.composes.push(args.payload.body);
      return compose ? compose(args.payload.body) : { ok: true, status: 202, body: { ingestionId: 'ingestion-1' } };
    }
    return { ok: true, status: 200, body: {} };
  };
  const files = names.map((name) => ({ name, type: '', size: 6, slice: () => new Blob([new Uint8Array(6)]) }));
  return { files, server };
}

function saveButton(editor) {
  return editor
    .querySelector('.editor-actions')
    .querySelectorAll('button')
    .find((node) => node.textContent.includes('Enregistrer')) || null;
}

const barTitle = (editor) => editor.querySelector('.inline-text.is-title').textContent;

// Types `value` in the title field of the bar and leaves it.
async function renameIn(editor, value) {
  editor.querySelector('.inline-edit.is-title').click();
  const input = editor.querySelector('.inline-input.is-title');
  input.value = value;
  input.dispatch('input');
  input.dispatch('blur');
  await flush();
}

test('les pistes envoyées, le montage part sur le board sous son titre et l’éditeur se ferme', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  let answer = null;
  const { files, server } = filesWithServer(['micro.flac', 'discord.flac'], {
    compose: () =>
      new Promise((resolve) => {
        answer = resolve;
      }),
  });
  await openMontageFromFiles(files, { labels: ['Micro', 'Discord'], title: 'Live du soir' });
  await flush();
  const editor = openedEditor();
  assert.equal(editor.querySelectorAll('.montage-clip').length, 2, 'chaque fichier envoyé devient un clip');
  assert.equal(editor.querySelector('.editor-status').textContent, '', 'plus rien n’attend');
  const save = saveButton(editor);
  assert.equal(save.disabled, false);
  assert.ok(save.classList.contains('is-primary'), 'c’est l’action principale');
  assert.ok(save.getAttribute('title'), 'le bouton explique ce qu’il fait');

  save.click();
  await flush();
  assert.equal(server.composes.length, 1);
  const [body] = server.composes;
  assert.equal(body.title, 'Live du soir');
  assert.equal(body.sources.length, 2);
  assert.equal(body.recipe.normalize, true, 'plusieurs pistes mixées : le serveur égalise le volume');
  // While the server answers, nothing can be sent twice.
  assert.equal(editor.querySelector('.editor-actions').querySelectorAll('button').length, 0);
  const veil = editor.querySelector('.editor-veil');
  assert.equal(veil.hidden, false, 'le message couvre l’éditeur');
  assert.equal(veil.textContent, 'Envoi du montage…');

  answer({ ok: true, status: 202, body: { ingestionId: 'ingestion-1' } });
  await flush();
  assert.equal(openedEditor(), null, 'l’éditeur se ferme une fois le montage accepté');
  assert.deepEqual(dom.toasts().filter((toast) => toast.error), []);
});

test('un montage refusé par le serveur le dit et l’éditeur reste ouvert pour réessayer', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const { files, server } = filesWithServer(['micro.flac', 'discord.flac'], {
    compose: () => ({ ok: false, status: 422, body: { error: 'invalid_recipe', message: 'Recette refusée.' } }),
  });
  await openMontageFromFiles(files, { title: 'Live' });
  await flush();
  const editor = openedEditor();
  saveButton(editor).click();
  await flush();
  assert.equal(server.composes.length, 1);
  assert.equal(openedEditor(), editor, 'l’éditeur reste ouvert');
  const errors = dom.toasts().filter((toast) => toast.error);
  assert.equal(errors.length, 1);
  assert.ok(errors[0].message, 'le refus est expliqué');
  assert.equal(saveButton(editor).disabled, false, 'le bouton revient pour réessayer');
});

// A montage of one sent file, whose board list answers when `holdList()`'s
// gate opens (at once without it), and whose sends wait for `answer`.
async function openSendableMontage() {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const jingle = boardAudio('item-5', 'Jingle', {});
  const sends = { answer: null };
  const { files, server } = filesWithServer(['micro.flac'], {
    compose: () =>
      new Promise((resolve) => {
        sends.answer = resolve;
      }),
  });
  let held = null;
  const upstream = window.__TAURI_INTERNALS__.invoke;
  window.__TAURI_INTERNALS__.invoke = async (command, args) => {
    const payload = (args && args.payload) || {};
    if (command === 'guild_api' && payload.method === 'GET' && payload.path.startsWith('/overlay/media-board/items?')) {
      if (held) {
        await held.opened;
      }
      return { ok: true, status: 200, body: { items: [jingle] } };
    }
    return upstream(command, args);
  };
  dom.setMediaMetadata(jingle.mediaUrl, { durationSec: 6, videoWidth: 0 });
  await openMontageFromFiles(files, { title: 'Live' });
  await flush();
  return {
    editor: openedEditor(),
    server,
    sends,
    holdList: () => (held = gate()),
  };
}

// Whether the frame holds `key` (its default action does not happen).
function keyHeld(key) {
  let held = false;
  dom.document.dispatchEvent({
    type: 'keydown',
    key,
    target: null,
    preventDefault() {
      held = true;
    },
    stopPropagation() {},
  });
  return held;
}

const REFUSED = { ok: false, status: 422, body: { error: 'invalid_recipe', message: 'Recette refusée.' } };

// While the montage is sent, its message covers the editor: a board list
// asked just before does not open over it, and no key lifts the message or
// reaches what lies under it, so nothing changes the montage being sent.
test('pendant l’envoi du montage, aucune liste ne s’ouvre et aucune touche ne lève le message', async () => {
  const bus = documentEventBus();
  try {
    const { editor, server, sends, holdList } = await openSendableMontage();
    const root = dom.document.getElementById('dialog-root');
    const veil = editor.querySelector('.editor-veil');
    const list = holdList();
    askForBoardList(editor);
    await flush();
    saveButton(editor).click();
    await flush();
    assert.equal(server.composes.length, 1);
    assert.equal(veil.hidden, false);
    list.open();
    await flush();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'la liste demandée juste avant ne s’ouvre pas');
    assert.equal(bus.count('livechat:items'), 0);
    for (const key of ['Escape', 'Tab', 'Enter', 's']) {
      assert.equal(keyHeld(key), true, `${key} est retenue`);
    }
    assert.equal(veil.hidden, false, 'Échap ne lève pas le message');
    assert.equal(veil.textContent, 'Envoi du montage…');
    sends.answer({ ok: true, status: 202, body: { ingestionId: 'ingestion-1' } });
    await flush();
    assert.equal(openedEditor(), null);
    assert.equal(root.querySelector('.montage-board-picker'), null);
    assert.deepEqual(errorToasts(), []);
  } finally {
    bus.restore();
  }
});

// A refused send gives the editor back as it was: the list open when the
// send started closed under the message, a list asked before it does not
// come back, and the editor works again (keys, the list, Escape).
test('un envoi refusé rend l’éditeur utilisable, sans la liste demandée avant', async () => {
  const bus = documentEventBus();
  try {
    const { editor, server, sends, holdList } = await openSendableMontage();
    const root = dom.document.getElementById('dialog-root');
    const veil = editor.querySelector('.editor-veil');
    askForBoardList(editor);
    await flush();
    assert.ok(root.querySelector('.montage-board-picker'));
    saveButton(editor).click();
    await flush();
    assert.equal(root.querySelector('.montage-board-picker'), null, 'la liste ouverte se ferme sous le message');
    sends.answer(REFUSED);
    await flush();
    assert.equal(veil.hidden, true, 'le message se retire');
    assert.deepEqual(errorToasts(), ['Recette refusée.']);
    assert.equal(saveButton(editor).disabled, false);

    const list = holdList();
    askForBoardList(editor);
    await flush();
    saveButton(editor).click();
    await flush();
    list.open();
    await flush();
    sends.answer(REFUSED);
    await flush();
    assert.equal(server.composes.length, 2);
    assert.equal(veil.hidden, true);
    assert.equal(root.querySelector('.montage-board-picker'), null, 'la liste demandée avant l’envoi ne revient pas');
    assert.equal(bus.count('livechat:items'), 0);

    assert.equal(keyHeld('Tab'), false, 'les touches passent à nouveau');
    const clips = editor.querySelectorAll('.montage-clip').length;
    askForBoardList(editor);
    await flush();
    root.querySelector('.montage-board-picker').querySelectorAll('.pick')[0].click();
    await flush();
    assert.equal(editor.querySelectorAll('.montage-clip').length, clips + 1, 'le média choisi est posé');
    pressEscape();
    assert.equal(veil.hidden, false, 'Échap demande avant de fermer');
    assert.equal(keyHeld('Tab'), false, 'sous la question, Tab passe d’un bouton à l’autre');
    assert.equal(veil.hidden, false, 'sans retirer la question');
    pressEscape();
    assert.equal(veil.hidden, true, 'Échap la retire');
    assert.ok(openedEditor());
  } finally {
    bus.restore();
  }
});

test('le titre vient du premier fichier, sans son extension, ou du titre donné', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const first = filesWithServer(['session.micro.flac', 'discord.flac']);
  await openMontageFromFiles(first.files);
  assert.equal(barTitle(openedEditor()), 'session.micro');
  assert.equal(
    openedEditor().querySelectorAll('.montage-track-label').length,
    0,
    'sans libellés, aucune piste n’est nommée',
  );

  resetWorld();
  const second = filesWithServer(['micro.flac', 'discord.flac']);
  await openMontageFromFiles(second.files, { labels: ['Micro'], title: '  Live du soir  ' });
  assert.equal(barTitle(openedEditor()), 'Live du soir');
  assert.deepEqual(
    openedEditor()
      .querySelectorAll('.montage-track-label')
      .map((node) => node.textContent),
    ['Micro'],
    'une piste sans libellé reste sans nom',
  );
});

test('renommer le montage change le titre envoyé ; un titre effacé revient au titre de départ', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const { files, server } = filesWithServer(['micro.flac', 'discord.flac']);
  await openMontageFromFiles(files);
  await flush();
  const editor = openedEditor();
  await renameIn(editor, 'Mon live');
  assert.equal(barTitle(editor), 'Mon live');
  await renameIn(editor, '');
  assert.equal(barTitle(editor), 'micro', 'le titre effacé reprend celui du fichier');
  saveButton(editor).click();
  await flush();
  assert.equal(server.composes[0].title, 'micro');

  resetWorld();
  const again = filesWithServer(['micro.flac', 'discord.flac']);
  await openMontageFromFiles(again.files);
  await flush();
  const other = openedEditor();
  await renameIn(other, 'Mon live');
  saveButton(other).click();
  await flush();
  assert.equal(again.server.composes[0].title, 'Mon live', 'le titre renommé est celui envoyé');
});

test('la scène part sur la première vidéo, sinon sur le premier son', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const { files, server } = filesWithServer(['micro.flac', 'camera.mp4']);
  await openMontageFromFiles(files);
  const stage = dom.findCreated((node) => node.tagName === 'VIDEO' || node.tagName === 'AUDIO');
  assert.equal(stage.tagName, 'VIDEO');
  assert.equal(server.urlNames.get(stage.src), 'camera.mp4');
});

test('une seule piste en cours d’envoi est annoncée au singulier', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const files = localFiles(['micro.flac']);
  await openMontageFromFiles(files);
  await flush();
  assert.equal(openedEditor().querySelector('.editor-status').textContent, 'Envoi d’une piste en cours…');
});

test('un premier fichier illisible affiche une erreur au lieu de l’éditeur', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const { files, server } = filesWithServer(['micro.flac', 'discord.flac'], { meta: { 'micro.flac': { error: true } } });
  await openMontageFromFiles(files);
  const editor = openedEditor();
  const stage = editor.querySelector('.editor-stage');
  assert.equal(stage.querySelector('h2').textContent, 'Média illisible');
  assert.match(stage.querySelector('p').textContent, /ne peut pas être lu/);
  assert.equal(saveButton(editor), null);
  assert.ok(server.revoked.includes([...server.urlNames.keys()][0]), 'l’adresse locale du fichier est libérée');
});

test('fermer l’éditeur le détruit et libère l’adresse locale du fichier de la scène', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const { files, server } = filesWithServer(['micro.flac', 'discord.flac']);
  await openMontageFromFiles(files);
  await flush();
  const editor = openedEditor();
  const stageUrl = [...server.urlNames.keys()][0];
  assert.equal(server.revoked.includes(stageUrl), false);
  editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer l’éditeur').click();
  // The montage counts as unsaved work: the editor asks first.
  const confirm = editor.querySelectorAll('button').find((node) => node.textContent === 'Abandonner');
  assert.ok(confirm, 'le montage en cours est une modification : l’éditeur demande');
  confirm.click();
  await flush();
  assert.equal(openedEditor(), null);
  assert.ok(server.revoked.includes(stageUrl), 'l’adresse de la scène est libérée');
  assert.equal(contexts.at(-1).state, 'closed', 'le mix est fermé');
});

test('un éditeur fermé pendant le chargement est détruit dès qu’il est prêt', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  let release = null;
  const holdFirst = new Promise((resolve) => {
    release = resolve;
  });
  const { files, server } = filesWithServer(['micro.flac', 'discord.flac'], { holdFirst });
  const opening = openMontageFromFiles(files);
  await flush();
  const editor = openedEditor();
  assert.ok(editor, 'le cadre est ouvert pendant le chargement');
  editor.querySelectorAll('button').find((node) => node.getAttribute('aria-label') === 'Fermer l’éditeur').click();
  assert.equal(openedEditor(), null);
  release();
  await opening;
  await flush();
  const stageUrl = [...server.urlNames.keys()][0];
  assert.ok(server.revoked.includes(stageUrl), 'l’éditeur construit trop tard est détruit');
  assert.equal(saveButton(editor), null, 'aucun bouton n’est remis dans un cadre fermé');
});

test('un montage fait dans l’éditeur d’un média du board part comme copie, sous le titre de la copie', async () => {
  resetWorld();
  state.info = { permissions: { addMedia: true } };
  const { server } = filesWithServer([]);
  globalThis.fetch = async (url) => {
    fetched.push(String(url));
    return {
      ok: true,
      blob: async () => Object.assign(new Blob([new Uint8Array(8)], { type: 'audio/flac' }), { name: 'concert.flac' }),
      arrayBuffer: async () => new ArrayBuffer(8),
    };
  };
  const item = {
    id: 'item-1',
    title: 'Concert',
    mediaUrl: 'https://overlay.test/concert.flac',
    media: { kind: 'audio', durationSec: 6, mime: 'audio/flac' },
    canEdit: false,
  };
  await openMediaEditor(item, 'Concert');
  await flush();
  const editor = openedEditor();
  // Two clips make a montage: the copy goes through the compose job. 40 px
  // lands inside the 6 s clip at any zoom (8 to 320 px per second).
  editor.querySelector('.montage-ruler').dispatch('pointerdown', { button: 0, clientX: 40, clientY: 10, pointerId: 1 });
  window.dispatch('pointerup', { clientX: 40, clientY: 10, pointerId: 1 });
  await flush();
  editor.querySelectorAll('button').find((node) => node.textContent === 'Couper').click();
  await flush();
  assert.equal(editor.querySelectorAll('.montage-clip').length, 2, 'le clip est coupé en deux');
  const copy = editor
    .querySelector('.editor-actions')
    .querySelectorAll('button')
    .find((node) => node.textContent === 'Enregistrer une copie');
  assert.equal(copy.disabled, false);
  copy.click();
  await flush();
  assert.equal(server.composes.length, 1);
  assert.equal(server.composes[0].title, editedTitle('Concert'));
  assert.equal(server.composes[0].recipe.clips.length, 2);
  assert.equal(openedEditor(), null);
});
