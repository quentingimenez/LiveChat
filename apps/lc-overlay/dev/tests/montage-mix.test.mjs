// Montage multipiste — l'aperçu mixé de toutes les pistes (montage-mix.js).
//
// L'éditeur lisait un seul élément média : la musique d'A2 ne s'entendait pas
// sous la voix d'A1. L'aperçu mixé décode chaque source et programme ses
// morceaux sur une horloge Web Audio commune. Ce fichier protège :
//  - la planification pure : chaque passage gardé d'un clip part à sa place sur
//    la frise, au bon endroit de sa source, pour la bonne durée et à la bonne
//    vitesse ; un départ au milieu d'un clip commence au bon échantillon ;
//  - le gain de chaque clip suit son volume, celui de sa piste (solo, mute) et
//    celui de sa propre retouche ; les fondus de la retouche tombent aux mêmes
//    instants que dans le rendu du serveur ;
//  - le moteur : un départ programme chaque morceau une fois sur une horloge
//    commune, son horloge donne le temps du projet, un réglage de volume ne
//    relance pas la lecture, un clip déplacé la relance ;
//  - un montage trop lourd à décoder n'est pas mixé (la lecture garde son
//    ancien comportement) et le signale tant qu'il l'est ; l'éditeur décide
//    s'il faut le dire (editor-multitrack.test.mjs) ;
//  - une source sans son décodable reste muette sans bloquer le reste ;
//  - les formes d'onde : les crêtes d'une source et la fenêtre qu'en montre un
//    clip rogné ou coupé.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  addClip,
  addSource,
  createMontage,
  findTrack,
  moveClip,
  placeFileLanes,
  removeClip,
  setTrackSolo,
  setTrackVolume,
} from '../../web/app/views/editor/montage-model.js';
import {
  MIX_BUDGET_BYTES,
  clipFadeEnvelope,
  clipMixGain,
  createMontageMix,
  envelopeAt,
  estimateDecodedBytes,
  mixLayoutKey,
  mixPieces,
} from '../../web/app/views/editor/montage-mix.js';
import { PEAKS_PER_SEC, clipWaveBars, peaksFromChannels } from '../../web/app/views/editor/montage-wave.js';

function sound(montage, id, durationSec = 10) {
  return addSource(montage, {
    itemId: `upload:${id}`,
    title: id,
    kind: 'audio',
    durationSec,
    mediaUrl: `blob:${id}`,
  });
}

function approx(actual, expected, label) {
  assert.ok(Math.abs(actual - expected) < 1e-6, `${label}: ${actual} au lieu de ${expected}`);
}

function assertPiece(piece, expected) {
  for (const [field, value] of Object.entries(expected)) {
    if (typeof value === 'number') {
      approx(piece[field], value, field);
    } else {
      assert.equal(piece[field], value, field);
    }
  }
}

// --- Planification pure -------------------------------------------------------

test('un clip part à sa place sur la frise, au point d’entrée de sa source', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', start: 2, inSec: 1, outSec: 5 });
  const [piece, ...rest] = mixPieces(montage, 0);
  assert.equal(rest.length, 0);
  assertPiece(piece, { clipId: clip.id, sourceId: clip.source, at: 2, offset: 1, duration: 4, rate: 1, gain: 1 });
});

test('partir au milieu d’un clip commence au bon endroit de la source', () => {
  const montage = createMontage();
  addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', start: 2, inSec: 1, outSec: 5 });
  const [piece] = mixPieces(montage, 3.5);
  assertPiece(piece, { at: 3.5, offset: 2.5, duration: 2.5 });
  // At or after its end the clip has nothing left to play.
  assert.deepEqual(mixPieces(montage, 6), []);
  assert.deepEqual(mixPieces(montage, 7), []);
});

test('la vitesse d’un clip devient le débit de lecture de sa source', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', start: 2, inSec: 0, outSec: 4 });
  clip.speed = 2;
  const [whole] = mixPieces(montage, 0);
  assertPiece(whole, { at: 2, offset: 0, duration: 4, rate: 2 });
  // One timeline second into the clip is two source seconds.
  const [late] = mixPieces(montage, 3);
  assertPiece(late, { at: 3, offset: 2, duration: 2, rate: 2 });
});

test('les passages coupés par la retouche sont sautés, morceau par morceau', () => {
  const montage = createMontage();
  const clip = addClip(montage, {
    sourceId: sound(montage, 'a').id,
    track: 'audio',
    start: 0,
    inSec: 1,
    outSec: 5,
    edit: { segments: [[0, 2], [3, 6]], speed: 2 },
  });
  clip.speed = 1;
  const pieces = mixPieces(montage, 0);
  assert.equal(pieces.length, 2);
  // Kept 1..2 then 3..5 at twice the speed: 0.5 s then 1 s on the timeline.
  assertPiece(pieces[0], { at: 0, offset: 1, duration: 1, rate: 2 });
  assertPiece(pieces[1], { at: 0.5, offset: 3, duration: 2, rate: 2 });
  // Starting inside the second passage skips the first one.
  const [inside] = mixPieces(montage, 1);
  assertPiece(inside, { at: 1, offset: 4, duration: 1, rate: 2 });
});

test('les clips de toutes les pistes, vidéo comprise, sont programmés dans l’ordre', () => {
  const montage = createMontage();
  const video = addSource(montage, {
    itemId: 'item-v',
    title: 'Vidéo',
    kind: 'video',
    durationSec: 8,
    mediaUrl: 'https://overlay.test/v.mp4',
  });
  placeFileLanes(montage, [{ name: 'a.flac' }, { name: 'b.flac' }]);
  const late = addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', layer: 0, start: 3 });
  const early = addClip(montage, { sourceId: sound(montage, 'b').id, track: 'audio', layer: 1, start: 1 });
  const picture = addClip(montage, { sourceId: video.id, track: 'video', start: 0, outSec: 2 });
  assert.deepEqual(
    mixPieces(montage, 0).map((piece) => piece.clipId),
    [picture.id, early.id, late.id],
  );
});

test('le gain d’un clip suit son volume, sa piste et sa retouche', () => {
  const { montage, clips } = threeLanes();
  const [micro, discord] = [0, 1].map((layer) => findTrack(montage, 'audio', layer));
  clips[0].volume = 0.5;
  setTrackVolume(micro, 2);
  clips[1].edit = { volume: 1.5 };
  clips[2].edit = { mute: true };
  assert.deepEqual(clips.map((clip) => clipMixGain(montage, clip)), [1, 1.5, 0]);

  // A soloed lane silences the others; a muted clip is silent.
  setTrackSolo(discord, true);
  assert.deepEqual(clips.map((clip) => clipMixGain(montage, clip)), [0, 1.5, 0]);
  setTrackSolo(discord, false);
  clips[0].muted = true;
  assert.equal(clipMixGain(montage, clips[0]), 0);
  // A GIF has no sound at all.
  clips[1].edit = { output: 'gif' };
  assert.equal(clipMixGain(montage, clips[1]), 0);
});

test('un réglage de volume ne change pas la clé de planification, un déplacement oui', () => {
  const { montage, clips } = threeLanes();
  const key = mixLayoutKey(montage);
  setTrackVolume(findTrack(montage, 'audio', 1), 0.2);
  setTrackSolo(findTrack(montage, 'audio', 2), true);
  clips[0].muted = true;
  assert.equal(mixLayoutKey(montage), key);
  assert.ok(moveClip(montage, clips[2].id, 1));
  assert.notEqual(mixLayoutKey(montage), key);
});

test('les fondus d’une retouche sont placés sur la frise comme dans le rendu', () => {
  const montage = createMontage();
  const source = sound(montage, 'a', 10);
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'audio',
    start: 2,
    edit: { fadeInSec: 1, fadeOutSec: 2 },
  });
  assert.deepEqual(clipFadeEnvelope(montage, clip), [[2, 0], [3, 1], [10, 1], [12, 0]]);
  approx(envelopeAt(clipFadeEnvelope(montage, clip), 2.5), 0.5, 'milieu du fondu d’entrée');
  approx(envelopeAt(clipFadeEnvelope(montage, clip), 11.5), 0.25, 'fin du fondu de sortie');
  assert.equal(envelopeAt(clipFadeEnvelope(montage, clip), 0), 0);
  assert.equal(envelopeAt(clipFadeEnvelope(montage, clip), 6), 1);

  // The edit fades the whole file it renders: a clip trimmed to 3..8 of it
  // starts after the fade-in and stops before the fade-out, at its own speed.
  clip.in = 3;
  clip.out = 8;
  clip.speed = 2;
  assert.deepEqual(clipFadeEnvelope(montage, clip), [[0.5, 0], [1, 1], [4.5, 1], [5.5, 0]]);
  assert.equal(envelopeAt(clipFadeEnvelope(montage, clip), 2), 1);
});

test('les fondus suivent les passages gardés, la vitesse et l’inversion de la retouche', () => {
  const montage = createMontage();
  const source = sound(montage, 'a', 10);
  // Kept 1..4 and 6..9 at twice the speed: a 3 s file. Fades longer than half
  // of it are cut to half, like on the server.
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'audio',
    start: 0,
    edit: { segments: [[1, 4], [6, 9]], speed: 2, fadeInSec: 2, fadeOutSec: 2 },
  });
  assert.deepEqual(clipFadeEnvelope(montage, clip), [[0, 0], [1.5, 1], [1.5, 1], [3, 0]]);
  // Reversed, the file is read from its end: a clip keeping 1..4 is the last
  // 1.5 s of the file, so it starts where the fade-out begins.
  clip.edit = { segments: [[1, 4], [6, 9]], speed: 2, fadeOutSec: 1, reverse: true };
  clip.out = 4;
  assert.deepEqual(clipFadeEnvelope(montage, clip), [[0.5, 1], [1.5, 0]]);
  // Without fades there is no envelope.
  clip.edit = { volume: 2 };
  assert.equal(clipFadeEnvelope(montage, clip), null);
});

test('la taille décodée d’une source est estimée en stéréo 32 bits', () => {
  assert.equal(estimateDecodedBytes(10, 48000), 10 * 48000 * 2 * 4);
  assert.equal(estimateDecodedBytes(0, 48000), 0);
  assert.equal(estimateDecodedBytes(Number.NaN, 48000), 0);
  assert.equal(estimateDecodedBytes(-5, 48000), 0);
  // Eight stereo tracks of two minutes fit in the budget.
  assert.ok(8 * estimateDecodedBytes(120, 48000) <= MIX_BUDGET_BYTES);
});

test('une retouche à 0 % coupe le clip ; un volume illisible, négatif ou infini compte pour 100 %', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', start: 0 });
  const gainWith = (volume) => {
    clip.edit = { volume };
    return clipMixGain(montage, clip);
  };
  assert.equal(gainWith(0), 0);
  assert.equal(gainWith(0.5), 0.5);
  assert.equal(gainWith(-1), 1);
  assert.equal(gainWith(Number.POSITIVE_INFINITY), 1);
  assert.equal(gainWith('fort'), 1);
});

test('un fondu seul, ou deux fondus qui tiennent dans le fichier, gardent leur longueur', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a', 10).id, track: 'audio', start: 0, edit: { fadeInSec: 6 } });
  // A lone fade longer than half of the file is not cut to half.
  assert.deepEqual(clipFadeEnvelope(montage, clip), [[0, 0], [6, 1]]);
  // Two fades filling the file exactly are not shortened either.
  clip.edit = { fadeInSec: 7, fadeOutSec: 3 };
  const points = clipFadeEnvelope(montage, clip);
  assert.deepEqual(points, [[0, 0], [7, 1], [7, 1], [10, 0]]);
  approx(envelopeAt(points, 8.5), 0.5, 'milieu du fondu de sortie');
  // After the last point the gain stays at the last one.
  assert.equal(envelopeAt(points, 11), 0);
});

test('un clip dont la source a disparu n’est pas programmé', () => {
  const montage = createMontage();
  const kept = addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', start: 0 });
  const orphan = addClip(montage, { sourceId: sound(montage, 'b').id, track: 'audio', layer: 0, start: 12 });
  montage.sources = montage.sources.filter((source) => source.id !== orphan.source);
  assert.deepEqual(
    mixPieces(montage, 0).map((piece) => piece.clipId),
    [kept.id],
  );
});

test('la clé de planification suit la vitesse, les coupes, les fondus et l’inversion de la retouche', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a').id, track: 'audio', start: 0, edit: { speed: 1 } });
  const keys = new Set([mixLayoutKey(montage)]);
  const edits = [
    { speed: 2 },
    { speed: 2, segments: [[0, 4]] },
    { speed: 2, segments: [[0, 5]] },
    { speed: 2, segments: [[0, 5]], fadeInSec: 1 },
    { speed: 2, segments: [[0, 5]], fadeInSec: 2 },
    { speed: 2, segments: [[0, 5]], fadeInSec: 2, fadeOutSec: 1 },
    { speed: 2, segments: [[0, 5]], fadeInSec: 2, fadeOutSec: 2 },
    { speed: 2, segments: [[0, 5]], fadeInSec: 2, fadeOutSec: 2, reverse: true },
  ];
  for (const edit of edits) {
    clip.edit = edit;
    keys.add(mixLayoutKey(montage));
  }
  assert.equal(keys.size, edits.length + 1, 'chaque réglage qui déplace le son change la clé');
});

// --- Moteur Web Audio (contexte simulé) ---------------------------------------

function threeLanes(durationSec = 10) {
  const montage = createMontage();
  const placements = placeFileLanes(montage, [
    { name: 'micro.flac', label: 'Micro' },
    { name: 'discord.flac', label: 'Discord' },
    { name: 'jeu.flac', label: 'Jeu' },
  ]);
  const clips = placements.map((placement, index) =>
    addClip(montage, {
      sourceId: sound(montage, `track-${index}`, durationSec).id,
      track: placement.track,
      layer: placement.layer,
      start: placement.start,
    }),
  );
  return { montage, clips };
}

function fakeBuffer(durationSec, sampleRate = 48000, fill = () => 0) {
  const length = Math.round(durationSec * sampleRate);
  const data = new Float32Array(length);
  for (let index = 0; index < length; index += 1) {
    data[index] = fill(index / sampleRate);
  }
  return {
    duration: durationSec,
    sampleRate,
    length,
    numberOfChannels: 1,
    getChannelData: () => data,
  };
}

class FakeContext {
  constructor() {
    this.currentTime = 0;
    this.sampleRate = 48000;
    this.state = 'suspended';
    this.destination = { name: 'destination' };
    this.sources = [];
    this.gains = [];
    this.closed = false;
  }

  resume() {
    this.state = 'running';
    return Promise.resolve();
  }

  close() {
    this.closed = true;
    return Promise.resolve();
  }

  createGain() {
    const events = [];
    const node = {
      gain: {
        value: 1,
        events,
        setValueAtTime(value, time) {
          events.push(['set', value, time]);
        },
        linearRampToValueAtTime(value, time) {
          events.push(['ramp', value, time]);
        },
      },
      outputs: [],
      connect(target) {
        node.outputs.push(target);
      },
      disconnect() {
        node.outputs = [];
      },
    };
    this.gains.push(node);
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

function mixFor(montage, options = {}) {
  const context = new FakeContext();
  const loads = [];
  const peaks = [];
  const mix = createMontageMix({
    montage,
    createContext: () => context,
    load: (source) => {
      loads.push(source.id);
      return options.load ? options.load(source) : Promise.resolve(fakeBuffer(source.durationSec));
    },
    masterGain: () => options.master ?? 1,
    budgetBytes: options.budgetBytes,
    onPeaks: (sourceId, values) => peaks.push([sourceId, values]),
  });
  return { mix, context, loads, peaks };
}

const playing = (context) => context.sources.filter((node) => node.started && !node.stopped);

test('le mix n’est prêt qu’une fois chaque source décodée, et chacune ne l’est qu’une fois', async () => {
  const { montage } = threeLanes();
  const { mix, loads, peaks } = mixFor(montage);
  assert.equal(mix.ready(), false);
  assert.equal(mix.play(0), false, 'un mix pas prêt ne prend pas la lecture');
  await mix.prepare();
  await mix.prepare();
  assert.equal(mix.ready(), true);
  assert.equal(loads.length, 3);
  assert.equal(peaks.length, 3, 'chaque source décodée donne sa forme d’onde');

  // A decoding still under way is not ready: playing would skip that lane.
  let release = null;
  const waiting = new Promise((resolve) => {
    release = resolve;
  });
  const slow = mixFor(threeLanes().montage, {
    load: (source) => waiting.then(() => fakeBuffer(source.durationSec)),
  });
  const prepared = slow.mix.prepare();
  await Promise.resolve();
  assert.equal(slow.mix.ready(), false, 'décodage en cours : pas encore prêt');
  assert.equal(slow.mix.play(0), false);
  release();
  await prepared;
  assert.equal(slow.mix.ready(), true);
});

test('lire programme chaque clip une fois, sur une même horloge, au bon endroit', async () => {
  const { montage, clips } = threeLanes();
  moveClip(montage, clips[2].id, 1.5);
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  context.currentTime = 10;

  assert.equal(mix.play(0.5), true);
  assert.equal(context.state, 'running');
  const started = playing(context).map((node) => node.started);
  assert.equal(started.length, 3);
  const base = started[0].when;
  assert.ok(base >= 10, 'la lecture part après l’instant présent');
  approx(started[0].offset, 0.5, 'A1 offset');
  approx(started[1].offset, 0.5, 'A2 offset');
  // A3 starts one second after the playhead, from its own first sample.
  approx(started[2].when - base, 1, 'A3 en retard d’une seconde');
  approx(started[2].offset, 0, 'A3 offset');
  approx(started[0].duration, 9.5, 'A1 durée');
});

test('l’horloge du mix donne le temps du projet', async () => {
  const { montage } = threeLanes();
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  context.currentTime = 4;
  mix.play(2);
  const lead = playing(context)[0].started.when - 4;
  // Before the scheduled start the project time stays where playback began.
  assert.equal(mix.time(), 2);
  context.currentTime = 4 + lead + 1.25;
  approx(mix.time(), 3.25, 'temps du projet');
  assert.equal(mix.running(), true);
  mix.stop();
  assert.equal(mix.running(), false);
  assert.equal(playing(context).length, 0, 'arrêter coupe chaque morceau');
});

test('rejouer au même endroit avec la même frise ne relance pas les morceaux', async () => {
  const { montage } = threeLanes();
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(0);
  const before = context.sources.length;
  setTrackVolume(findTrack(montage, 'audio', 1), 0.25);
  assert.equal(mix.play(mix.time()), true);
  assert.equal(context.sources.length, before, 'aucun nouveau morceau');
  assert.equal(playing(context).length, 3);
});

test('un clip déplacé ou un saut de la tête relance la programmation', async () => {
  const { montage, clips } = threeLanes();
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(0);
  assert.ok(moveClip(montage, clips[0].id, 0.5));
  mix.play(mix.time());
  assert.equal(playing(context).length, 3);
  assert.equal(context.sources.filter((node) => node.stopped).length, 3, 'les anciens morceaux sont arrêtés');
  mix.play(4);
  assert.equal(context.sources.filter((node) => node.stopped).length, 6);
  approx(playing(context)[1].started.offset, 4, 'A2 repart à 4 s');
});

test('un volume, un solo ou un mute change le gain en direct, sans relancer', async () => {
  const { montage, clips } = threeLanes();
  const { mix, context } = mixFor(montage, { master: 0.5 });
  await mix.prepare();
  mix.play(0);
  const clipGain = (index) => {
    const node = playing(context).find((source) => source.clipId === clips[index].id);
    return node.outputs[0].gain.value;
  };
  assert.deepEqual([0, 1, 2].map(clipGain), [1, 1, 1]);
  const master = playing(context)[0].outputs[0].outputs[0];
  assert.equal(master.gain.value, 0.5, 'le volume d’aperçu de la guilde s’applique au mix');

  setTrackSolo(findTrack(montage, 'audio', 2), true);
  setTrackVolume(findTrack(montage, 'audio', 2), 1.5);
  mix.refreshGains();
  assert.deepEqual([0, 1, 2].map(clipGain), [0, 0, 1.5]);
  assert.equal(context.sources.filter((node) => node.stopped).length, 0);
});

test('un clip muet au départ est quand même programmé : le rétablir s’entend', async () => {
  const { montage, clips } = threeLanes();
  findTrack(montage, 'audio', 1).muted = true;
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(0);
  assert.equal(playing(context).length, 3);
  findTrack(montage, 'audio', 1).muted = false;
  mix.refreshGains();
  const node = playing(context).find((source) => source.clipId === clips[1].id);
  assert.equal(node.outputs[0].gain.value, 1);
});

test('un montage trop lourd à décoder n’est pas mixé, et le signale tant qu’il l’est', async () => {
  const { montage, clips } = threeLanes(60);
  const budgetBytes = 2 * estimateDecodedBytes(60, 48000);
  const { mix, loads } = mixFor(montage, { budgetBytes });
  assert.equal(mix.tooHeavy(), false, 'rien n’est jugé avant la première préparation');
  await mix.prepare();
  await mix.prepare();
  assert.equal(mix.ready(), false);
  assert.equal(loads.length, 0, 'rien n’est décodé');
  assert.equal(mix.tooHeavy(), true);
  assert.equal(mix.play(0), false);
  // One lane less fits the budget: the next preparation says so.
  montage.clips = montage.clips.filter((clip) => clip.id !== clips[2].id);
  await mix.prepare();
  assert.equal(mix.tooHeavy(), false);
  assert.equal(mix.ready(), true);
});

test('une source sans son décodable reste muette sans bloquer le mix', async () => {
  const { montage, clips } = threeLanes();
  const { mix, context } = mixFor(montage, {
    load: (source) =>
      source.id === clips[1].source ? Promise.reject(new Error('no audio track')) : Promise.resolve(fakeBuffer(source.durationSec)),
  });
  await mix.prepare();
  assert.equal(mix.ready(), true);
  mix.play(0);
  assert.deepEqual(
    playing(context).map((node) => node.clipId),
    [clips[0].id, clips[2].id],
  );
});

test('une source ajoutée plus tard est décodée à son tour', async () => {
  const { montage } = threeLanes();
  const { mix, loads } = mixFor(montage);
  await mix.prepare();
  const extra = sound(montage, 'extra', 4);
  addClip(montage, { sourceId: extra.id, track: 'audio', layer: 0 });
  assert.equal(mix.ready(), false, 'la nouvelle source n’est pas encore décodée');
  await mix.prepare();
  assert.equal(mix.ready(), true);
  assert.deepEqual(loads.slice(3), [extra.id]);
});

test('un clip avec des fondus passe par un gain programmé sur l’horloge du mix', async () => {
  const montage = createMontage();
  const source = sound(montage, 'a', 10);
  addClip(montage, { sourceId: source.id, track: 'audio', start: 2, edit: { fadeInSec: 1, fadeOutSec: 2 } });
  const plain = addClip(montage, { sourceId: sound(montage, 'b', 4).id, track: 'audio', start: 12 });
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  context.currentTime = 5;
  mix.play(2.5);
  const [faded, other] = playing(context);
  const fade = faded.outputs[0].outputs[0];
  const master = other.outputs[0].outputs[0];
  assert.notEqual(fade, master, 'le clip avec fondus a son propre gain');
  assert.equal(fade.outputs[0], master);
  assert.equal(other.clipId, plain.id);
  const base = faded.started.when;
  // From 2.5 s: half-way through the fade-in, then the fade-out from 10 to 12 s.
  assert.deepEqual(
    fade.gain.events.map(([type, value, time]) => [type, value, Math.round((time - base) * 1000) / 1000]),
    [
      ['set', 0.5, 0],
      ['ramp', 1, 0.5],
      ['ramp', 1, 7.5],
      ['ramp', 0, 9.5],
    ],
  );
  mix.stop();
  assert.deepEqual(fade.outputs, [], 'arrêter débranche aussi le gain des fondus');
});

test('détruire le mix arrête tout et ferme le contexte', async () => {
  const { montage } = threeLanes();
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(0);
  mix.destroy();
  assert.equal(playing(context).length, 0);
  assert.equal(context.closed, true);
  assert.equal(mix.play(0), false);
});

test('seules les sources utilisées par un clip sont décodées', async () => {
  const { montage } = threeLanes();
  sound(montage, 'inutilisée', 4);
  const { mix, loads } = mixFor(montage);
  await mix.prepare();
  assert.equal(loads.length, 3);
  assert.equal(mix.ready(), true);
});

test('une source que plus aucun clip n’utilise est libérée', async () => {
  const { montage, clips } = threeLanes();
  const { mix, loads } = mixFor(montage);
  await mix.prepare();
  const freed = clips[2].source;
  removeClip(montage, clips[2].id);
  await mix.prepare();
  // Used again, it is decoded again: its buffer was not kept.
  addClip(montage, { sourceId: freed, track: 'audio', layer: 2, start: 0 });
  await mix.prepare();
  assert.equal(loads.filter((id) => id === freed).length, 2);
});

test('un montage qui tient tout juste dans le budget est mixé', async () => {
  const budgetBytes = 3 * estimateDecodedBytes(10, 48000);
  const { mix } = mixFor(threeLanes(10).montage, { budgetBytes });
  await mix.prepare();
  assert.equal(mix.ready(), true);
  assert.equal(mix.tooHeavy(), false);
});

test('sans volume d’aperçu fourni, le mix joue à plein volume, dans un seul contexte audio', async () => {
  const { montage } = threeLanes();
  const context = new FakeContext();
  let created = 0;
  const mix = createMontageMix({
    montage,
    createContext: () => {
      created += 1;
      return context;
    },
    load: (source) => Promise.resolve(fakeBuffer(source.durationSec)),
  });
  assert.equal(mix.running(), false, 'un mix neuf ne tourne pas');
  await mix.prepare();
  await mix.prepare();
  assert.equal(created, 1);
  mix.play(0);
  assert.equal(context.gains[0].gain.value, 1);
});

test('le volume d’aperçu suit la guilde en direct, même avant le premier décodage', async () => {
  const { montage } = threeLanes();
  const options = { master: 1 };
  const { mix, context } = mixFor(montage, options);
  mix.refreshGains();
  await mix.prepare();
  mix.play(0);
  options.master = 0.25;
  mix.refreshGains();
  assert.equal(context.gains[0].gain.value, 0.25);
});

test('chaque source décodée donne la forme d’onde de son son', async () => {
  const { montage } = threeLanes(2);
  const { mix, peaks } = mixFor(montage, {
    load: (source) => Promise.resolve(fakeBuffer(source.durationSec, 48000, () => 0.5)),
  });
  await mix.prepare();
  const [, values] = peaks[0];
  assert.equal(values.length, 2 * PEAKS_PER_SEC);
  assert.ok(values.every((value) => value === 1), 'un son constant donne une forme pleine');
});

test('une source décodée en rien, ou finie après la destruction, ne casse pas le mix', async () => {
  const { montage, clips } = threeLanes();
  const { mix, context, peaks } = mixFor(montage, {
    load: (source) => Promise.resolve(source.id === clips[0].source ? null : fakeBuffer(source.durationSec)),
  });
  await mix.prepare();
  assert.equal(mix.ready(), true);
  assert.equal(peaks.length, 2);
  mix.play(0);
  assert.deepEqual(
    playing(context).map((node) => node.clipId),
    [clips[1].id, clips[2].id],
  );

  // Destroyed while decoding: the late buffers report no waveform.
  let release = null;
  const waiting = new Promise((resolve) => {
    release = resolve;
  });
  const late = mixFor(threeLanes().montage, { load: (source) => waiting.then(() => fakeBuffer(source.durationSec)) });
  const prepared = late.mix.prepare();
  late.mix.destroy();
  release();
  await prepared;
  assert.equal(late.peaks.length, 0);
});

test('un mix détruit, même jamais préparé ou vide, ne décode ni ne rejoue plus rien', async () => {
  // Never prepared: destroying it does not touch a context it never had.
  mixFor(threeLanes().montage).mix.destroy();

  const { mix, loads } = mixFor(threeLanes().montage);
  mix.destroy();
  await mix.prepare();
  assert.equal(loads.length, 0);
  assert.equal(mix.ready(), false);

  // An empty montage has nothing to decode, but no context before prepare()
  // and none to play in once destroyed.
  const empty = mixFor(createMontage());
  assert.equal(empty.mix.ready(), false);
  assert.equal(empty.mix.play(0), false);
  await empty.mix.prepare();
  assert.equal(empty.mix.ready(), true);
  empty.mix.destroy();
  assert.equal(empty.mix.ready(), false);
  assert.equal(empty.mix.play(0), false);
});

test('à l’arrêt, l’horloge du mix ne bouge plus', async () => {
  const { montage } = threeLanes();
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  assert.equal(mix.time(), 0);
  mix.play(1);
  context.currentTime = 2;
  const reached = mix.time();
  assert.ok(reached > 1);
  mix.stop();
  context.currentTime = 5;
  assert.equal(mix.time(), reached);
});

test('rejouer au même endroit, loin du début, garde aussi les morceaux en cours', async () => {
  const { montage } = threeLanes();
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(5);
  const before = context.sources.length;
  assert.equal(mix.play(mix.time()), true);
  assert.equal(context.sources.length, before);
});

test('un fondu lu avant le début de son clip part à l’heure du clip', async () => {
  const montage = createMontage();
  addClip(montage, { sourceId: sound(montage, 'a', 10).id, track: 'audio', start: 2, edit: { fadeInSec: 1, fadeOutSec: 2 } });
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(0);
  const [node] = playing(context);
  const fade = node.outputs[0].outputs[0];
  // The piece starts 2 s after the scheduling base.
  const base = node.started.when - 2;
  assert.deepEqual(
    fade.gain.events.map(([type, value, time]) => [type, value, Math.round((time - base) * 1000) / 1000]),
    [
      ['set', 0, 2],
      ['ramp', 1, 3],
      ['ramp', 1, 10],
      ['ramp', 0, 12],
    ],
  );
});

test('les morceaux d’un même clip coupé partagent son gain de fondu', async () => {
  const montage = createMontage();
  addClip(montage, {
    sourceId: sound(montage, 'a', 10).id,
    track: 'audio',
    start: 0,
    edit: { segments: [[0, 2], [4, 6]], fadeInSec: 1 },
  });
  const { mix, context } = mixFor(montage);
  await mix.prepare();
  mix.play(0);
  const [first, second] = playing(context);
  assert.ok(second, 'deux passages gardés, deux morceaux');
  assert.equal(first.outputs[0].outputs[0], second.outputs[0].outputs[0]);
  // The master, one gain per piece and a single fade.
  assert.equal(context.gains.length, 4);
});

// --- Formes d'onde --------------------------------------------------------------

test('les crêtes d’une source sont mesurées par tranche et ramenées à la plus forte', () => {
  // 1 s at 1000 Hz: silent for 0.5 s, then a 0.25 then 0.5 amplitude.
  const sampleRate = 1000;
  const data = new Float32Array(sampleRate);
  for (let index = 500; index < 750; index += 1) {
    data[index] = index % 2 ? 0.25 : -0.25;
  }
  for (let index = 750; index < 1000; index += 1) {
    data[index] = index % 2 ? -0.5 : 0.5;
  }
  const peaks = peaksFromChannels([data], sampleRate, 4);
  assert.equal(peaks.length, 4);
  assert.deepEqual([...peaks], [0, 0, 0.5, 1]);
  // The loudest channel of each slice counts.
  const quiet = new Float32Array(sampleRate);
  const loud = new Float32Array(sampleRate).fill(0.8);
  assert.deepEqual([...peaksFromChannels([quiet, loud], sampleRate, 2)], [1, 1]);
  // Silence stays at zero instead of dividing by zero.
  assert.deepEqual([...peaksFromChannels([quiet], sampleRate, 2)], [0, 0]);
  assert.equal(PEAKS_PER_SEC, 100);
});

test('la forme d’onde d’un clip montre la fenêtre de sa source après rognage', () => {
  const montage = createMontage();
  const source = sound(montage, 'a', 4);
  // One peak per second: loud, quiet, quieter, silent. The loud first second
  // is trimmed off: no bar may show it.
  const peaks = Float32Array.from([1, 0.5, 0.25, 0]);
  const clip = addClip(montage, { sourceId: source.id, track: 'audio', start: 3, inSec: 1, outSec: 3 });
  const bars = clipWaveBars(clip, peaks, { pxPerSec: 10, step: 5, perSecond: 1 });
  // 2 s at 10 px/s: four bars of 5 px, from the clip's own first pixel.
  assert.deepEqual(bars.map((bar) => bar.x), [0, 5, 10, 15]);
  assert.deepEqual(bars.map((bar) => bar.peak), [0.5, 0.5, 0.25, 0.25]);
});

test('la forme d’onde d’un clip coupé saute les passages retirés', () => {
  const montage = createMontage();
  const source = sound(montage, 'a', 4);
  const peaks = Float32Array.from([0.25, 0, 0, 1]);
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'audio',
    start: 0,
    edit: { segments: [[0, 1], [3, 4]] },
  });
  const bars = clipWaveBars(clip, peaks, { pxPerSec: 10, step: 10, perSecond: 1 });
  assert.deepEqual(bars.map((bar) => bar.peak), [0.25, 1]);
});

test('une forme d’onde vide ou absente ne dessine rien', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a', 4).id, track: 'audio', start: 0 });
  assert.deepEqual(clipWaveBars(clip, null, { pxPerSec: 10 }), []);
  assert.deepEqual(clipWaveBars(clip, new Float32Array(0), { pxPerSec: 10 }), []);
  // A zero step would never move on.
  assert.deepEqual(clipWaveBars(clip, Float32Array.from([1, 1, 1, 1]), { pxPerSec: 10, step: 0 }), []);
});

test('les crêtes gardent l’échantillon le plus fort de chaque tranche et ignorent les canaux vides', () => {
  const sampleRate = 1000;
  const data = new Float32Array(sampleRate);
  // First half-second: a loud sample in the middle, quieter ones after it.
  data[100] = 0.8;
  data[200] = 0.1;
  // Second half-second: half as loud.
  data[700] = -0.4;
  assert.deepEqual([...peaksFromChannels([data], sampleRate, 2)], [1, 0.5]);
  assert.deepEqual([...peaksFromChannels([null, new Float32Array(0), data], sampleRate, 2)], [1, 0.5]);
  assert.equal(peaksFromChannels(null, sampleRate, 2).length, 0);
});

test('la forme d’onde lit plusieurs crêtes par seconde, depuis le point d’entrée du clip', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a', 2).id, track: 'audio', start: 3 });
  // Four peaks per second: the first second peaks at its very end, the second
  // one is quieter throughout its loudest quarter.
  const peaks = Float32Array.from([0, 0, 0, 1, 0, 0, 0, 0.5]);
  const bars = clipWaveBars(clip, peaks, { pxPerSec: 10, step: 10, perSecond: 4 });
  assert.deepEqual(
    bars.map((bar) => [bar.x, bar.peak]),
    [
      [0, 1],
      [10, 0.5],
    ],
  );
});

test('une source plus courte que prévu montre sa dernière crête jusqu’au bout du clip', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a', 4).id, track: 'audio', start: 0 });
  const bars = clipWaveBars(clip, Float32Array.from([0.25, 0.75]), { pxPerSec: 10, step: 10, perSecond: 1 });
  assert.deepEqual(
    bars.map((bar) => bar.peak),
    [0.25, 0.75, 0.75, 0.75],
  );
});

test('une barre plus large qu’une crête s’arrête une demi-crête avant son bord', () => {
  const montage = createMontage();
  const clip = addClip(montage, { sourceId: sound(montage, 'a', 41).id, track: 'audio', start: 0 });
  // At 0.1 px/s a 2.03 px bar covers 20.3 s: peaks 0 to 19, not the loud
  // 20th one whose second the bar only grazes.
  const peaks = new Float32Array(41);
  peaks[19] = 0.5;
  peaks[20] = 1;
  const [first] = clipWaveBars(clip, peaks, { pxPerSec: 0.1, step: 2.03, perSecond: 1 });
  assert.equal(first.peak, 0.5);
});
