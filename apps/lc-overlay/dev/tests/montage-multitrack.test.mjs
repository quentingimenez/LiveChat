// Montage multipiste — des fichiers posés chacun sur sa piste, le volume et le
// solo de chaque piste, et ce que la recette en garde.
//
// Ce fichier protège :
//  - N fichiers ouverts ensemble (les pistes d'un enregistrement) donnent N
//    pistes de leur famille, dans l'ordre, chacune nommée et posée à 0 s ; un
//    fichier de trop ou d'un format inconnu n'a pas de piste ;
//  - le volume d'une piste est borné comme celui d'un clip côté serveur
//    (0 à 3) ;
//  - le solo coupe les autres pistes, le mute coupe la sienne, et la recette
//    traduit les deux en `muted` par clip : le format serveur ne change pas ;
//  - le volume envoyé est le produit clip × piste, borné à 3, au millième ;
//  - un clip seul dont la piste est réglée n'est plus « le média entier » :
//    l'export passe par le montage, sinon le réglage serait perdu ;
//  - la recette demande la normalisation quand le son de plusieurs pistes est
//    mélangé, et seulement alors.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  MAX_LAYERS,
  MAX_VOLUME,
  addClip,
  addSource,
  addTrack,
  buildComposePayload,
  clipMontageMuted,
  clipMontageVolume,
  createMontage,
  findTrack,
  isWholeSourceClip,
  laneGain,
  mixesSeveralLanes,
  placeFileLanes,
  setTrackSolo,
  setTrackVolume,
  trackId,
} from '../../web/app/views/editor/montage-model.js';

function sound(montage, id, durationSec = 10) {
  return addSource(montage, {
    itemId: `upload:${id}`,
    title: id,
    kind: 'audio',
    durationSec,
    mediaUrl: `blob:${id}`,
  });
}

// Three recorder tracks, each on its own lane from 0 s, like the editor opens
// them.
function recorderMontage() {
  const montage = createMontage();
  const placements = placeFileLanes(montage, [
    { name: 'micro.flac', label: 'Micro' },
    { name: 'discord.flac', label: 'Discord' },
    { name: 'jeu.flac', label: 'Jeu' },
  ]);
  const clips = placements.map((placement, index) =>
    addClip(montage, {
      sourceId: sound(montage, `track-${index}`).id,
      track: placement.track,
      layer: placement.layer,
      start: placement.start,
    }),
  );
  return { montage, clips };
}

function sentClip(payload, layer) {
  return payload.recipe.clips.find((clip) => clip.track === 'audio' && clip.layer === layer);
}

test('N fichiers son ouverts ensemble donnent N pistes A1..AN nommées, à 0 s', () => {
  const montage = createMontage();
  const placements = placeFileLanes(montage, [
    { name: 'micro.flac', label: 'Micro' },
    { name: 'discord.flac', label: ' Discord ' },
    { name: 'jeu.flac' },
  ]);

  assert.deepEqual(placements, [
    { track: 'audio', layer: 0, start: 0 },
    { track: 'audio', layer: 1, start: 0 },
    { track: 'audio', layer: 2, start: 0 },
  ]);
  assert.deepEqual(
    montage.tracks.filter((track) => track.kind === 'audio').map((track) => [trackId(track), track.label]),
    [
      ['A1', 'Micro'],
      ['A2', 'Discord'],
      ['A3', ''],
    ],
  );
  // The video lane of a new montage is untouched.
  assert.equal(montage.tracks.filter((track) => track.kind === 'video').length, 1);
});

test('chaque famille a ses propres pistes : une vidéo parmi des sons prend V1', () => {
  const montage = createMontage();
  const placements = placeFileLanes(montage, [
    { name: 'voix.wav', label: 'Voix' },
    { name: 'capture.mp4', label: 'Écran' },
    { name: 'musique.mp3', label: 'Musique' },
  ]);
  assert.deepEqual(placements, [
    { track: 'audio', layer: 0, start: 0 },
    { track: 'video', layer: 0, start: 0 },
    { track: 'audio', layer: 1, start: 0 },
  ]);
  assert.equal(findTrack(montage, 'video', 0).label, 'Écran');
  assert.equal(findTrack(montage, 'audio', 1).label, 'Musique');
});

test('un fichier inconnu ou au-delà de la huitième piste n’a pas de place', () => {
  const montage = createMontage();
  const entries = Array.from({ length: MAX_LAYERS + 1 }, (_, index) => ({ name: `piste-${index}.flac` }));
  entries.splice(2, 0, { name: 'notes.txt', label: 'Notes' });
  const placements = placeFileLanes(montage, entries);

  assert.equal(placements.length, entries.length);
  assert.equal(placements[2], null, 'un .txt n’est pas un média de montage');
  assert.equal(placements[placements.length - 1], null, 'la neuvième piste son n’existe pas');
  const placed = placements.filter(Boolean);
  assert.equal(placed.length, MAX_LAYERS);
  assert.deepEqual(
    placed.map((placement) => placement.layer),
    Array.from({ length: MAX_LAYERS }, (_, index) => index),
  );
  assert.equal(montage.tracks.filter((track) => track.kind === 'audio').length, MAX_LAYERS);
  // The refused text file named no lane.
  assert.ok(!montage.tracks.some((track) => track.label === 'Notes'));
});

test('un nom de piste trop long est raccourci, un nom vide reste vide', () => {
  const montage = createMontage();
  placeFileLanes(montage, [{ name: 'a.flac', label: 'x'.repeat(80) }, { name: 'b.flac', label: '   ' }]);
  assert.equal(findTrack(montage, 'audio', 0).label.length, 24);
  assert.equal(findTrack(montage, 'audio', 1).label, '');
});

test('une piste neuve est audible, sans solo, à 100 %', () => {
  const montage = createMontage();
  for (const track of [...montage.tracks, addTrack(montage, 'audio', { label: 'Jeu' })]) {
    assert.equal(track.volume, 1);
    assert.equal(track.solo, false);
    assert.equal(laneGain(montage, track), 1);
  }
  assert.equal(findTrack(montage, 'audio', 1).label, 'Jeu');
});

test('le volume d’une piste est borné de 0 à 3, au centième', () => {
  const track = createMontage().tracks[1];
  assert.equal(MAX_VOLUME, 3);
  assert.equal(setTrackVolume(track, 1.234), 1.23);
  assert.equal(track.volume, 1.23);
  assert.equal(setTrackVolume(track, 3), 3);
  assert.equal(setTrackVolume(track, 3.5), 3);
  assert.equal(setTrackVolume(track, -1), 0);
  assert.equal(setTrackVolume(track, 0), 0);
  // An unusable value keeps the lane at its previous level.
  setTrackVolume(track, 0.5);
  assert.equal(setTrackVolume(track, Number.NaN), 0.5);
  assert.equal(setTrackVolume(track, 'abc'), 0.5);
  assert.equal(setTrackVolume(track, '2'), 0.5);
  assert.equal(setTrackVolume(track, null), 0.5);
});

test('une piste ajoutée sans nom n’en a pas, et une liste absente ne place rien', () => {
  const montage = createMontage();
  assert.equal(addTrack(montage, 'audio').label, '');
  assert.deepEqual(placeFileLanes(montage, null), []);
  assert.deepEqual(placeFileLanes(montage, undefined), []);
});

test('le solo d’une piste coupe les autres, le mute coupe la sienne', () => {
  const { montage } = recorderMontage();
  const [micro, discord, game] = [0, 1, 2].map((layer) => findTrack(montage, 'audio', layer));
  setTrackVolume(discord, 0.5);

  assert.deepEqual([micro, discord, game].map((track) => laneGain(montage, track)), [1, 0.5, 1]);

  setTrackSolo(discord, true);
  assert.deepEqual([micro, discord, game].map((track) => laneGain(montage, track)), [0, 0.5, 0]);

  // Two soloed lanes both sound.
  setTrackSolo(game, true);
  assert.deepEqual([micro, discord, game].map((track) => laneGain(montage, track)), [0, 0.5, 1]);

  // A mute wins over the lane's own solo.
  game.muted = true;
  assert.deepEqual([micro, discord, game].map((track) => laneGain(montage, track)), [0, 0.5, 0]);

  setTrackSolo(discord, false);
  setTrackSolo(game, false);
  game.muted = false;
  assert.deepEqual([micro, discord, game].map((track) => laneGain(montage, track)), [1, 0.5, 1]);
});

test('le solo d’une piste son coupe aussi le son des pistes vidéo', () => {
  const montage = createMontage();
  const video = findTrack(montage, 'video', 0);
  const audio = findTrack(montage, 'audio', 0);
  setTrackSolo(audio, true);
  assert.equal(laneGain(montage, video), 0);
  assert.equal(laneGain(montage, audio), 1);
});

test('la recette porte volume clip × piste et muted pour le solo et le mute', () => {
  const { montage, clips } = recorderMontage();
  const [micro, discord, game] = [0, 1, 2].map((layer) => findTrack(montage, 'audio', layer));
  clips[0].volume = 1.5;
  setTrackVolume(micro, 1.2);
  setTrackVolume(discord, 0.4);
  setTrackSolo(micro, true);
  setTrackSolo(discord, true);

  const payload = buildComposePayload(montage);
  assert.equal(payload.recipe.clips.length, 3);
  assert.deepEqual(
    [0, 1, 2].map((layer) => {
      const sent = sentClip(payload, layer);
      return [sent.volume, sent.muted];
    }),
    [
      [1.8, false],
      [0.4, false],
      [1, true],
    ],
  );
  assert.equal(clipMontageVolume(montage, clips[0]), 1.8);
  assert.equal(clipMontageMuted(montage, clips[2]), true);

  // Muting the soloed lane silences it in the recipe as well.
  micro.muted = true;
  assert.equal(sentClip(buildComposePayload(montage), 0).muted, true);
  assert.equal(game.solo, false);
});

test('le volume envoyé reste sous le plafond du serveur et tombe sur le millième', () => {
  const { montage, clips } = recorderMontage();
  const micro = findTrack(montage, 'audio', 0);
  const discord = findTrack(montage, 'audio', 1);
  clips[0].volume = 2;
  setTrackVolume(micro, 2.5);
  // 0.7 × 0.3 is 0.21 on paper and 0.21000000000000002 in floating point.
  clips[1].volume = 0.7;
  setTrackVolume(discord, 0.3);

  const payload = buildComposePayload(montage);
  assert.equal(sentClip(payload, 0).volume, MAX_VOLUME);
  assert.equal(sentClip(payload, 1).volume, 0.21);
});

test('un clip seul dont la piste est réglée part en montage, pas en édition simple', () => {
  for (const change of [
    (track) => setTrackVolume(track, 0.8),
    (track) => {
      track.muted = true;
    },
  ]) {
    const montage = createMontage();
    const source = sound(montage, 'seul', 6);
    const clip = addClip(montage, { sourceId: source.id, track: 'audio', start: 0 });
    // A lone clip on the first lane: still the whole media.
    assert.equal(isWholeSourceClip(montage, clip), true);
    change(findTrack(montage, 'audio', 0));
    assert.equal(isWholeSourceClip(montage, clip), false);
  }
});

test('un clip seul dont la vidéo est masquée par sa piste part en montage', () => {
  const montage = createMontage();
  const source = addSource(montage, {
    itemId: 'item-1',
    title: 'Vidéo',
    kind: 'video',
    durationSec: 6,
    mediaUrl: 'https://overlay.test/v.mp4',
  });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0 });
  assert.equal(isWholeSourceClip(montage, clip), true);
  findTrack(montage, 'video', 0).hidden = true;
  assert.equal(isWholeSourceClip(montage, clip), false);
});

test('la recette demande la normalisation dès que plusieurs pistes se mélangent', () => {
  const { montage, clips } = recorderMontage();
  assert.equal(mixesSeveralLanes(montage), true);
  assert.equal(buildComposePayload(montage).recipe.normalize, true);

  // Only one lane left audible: nothing is mixed.
  setTrackSolo(findTrack(montage, 'audio', 2), true);
  assert.equal(mixesSeveralLanes(montage), false);
  assert.equal(buildComposePayload(montage).recipe.normalize, false);
  setTrackSolo(findTrack(montage, 'audio', 2), false);

  // A muted clip, a muted lane and a lane at 0 % add no sound to the mix.
  clips[0].muted = true;
  findTrack(montage, 'audio', 1).muted = true;
  assert.equal(mixesSeveralLanes(montage), false);
  clips[0].muted = false;
  setTrackVolume(findTrack(montage, 'audio', 0), 0);
  assert.equal(mixesSeveralLanes(montage), false);
  setTrackVolume(findTrack(montage, 'audio', 0), 1);
  assert.equal(mixesSeveralLanes(montage), true);
});

test('deux clips à la suite sur une même piste ne sont pas un mélange', () => {
  const montage = createMontage();
  const first = sound(montage, 'a', 4);
  const second = sound(montage, 'b', 4);
  addClip(montage, { sourceId: first.id, track: 'audio', start: 0 });
  addClip(montage, { sourceId: second.id, track: 'audio' });
  assert.equal(montage.clips.length, 2);
  assert.equal(mixesSeveralLanes(montage), false);
  assert.equal(buildComposePayload(montage).recipe.normalize, false);
});

test('le son d’une vidéo sur V1 et une musique sur A1 se mélangent', () => {
  const montage = createMontage();
  const video = addSource(montage, {
    itemId: 'item-v',
    title: 'Vidéo',
    kind: 'video',
    durationSec: 6,
    mediaUrl: 'https://overlay.test/v.mp4',
  });
  const music = sound(montage, 'musique', 6);
  addClip(montage, { sourceId: video.id, track: 'video', start: 0 });
  addClip(montage, { sourceId: music.id, track: 'audio', start: 0 });
  assert.equal(mixesSeveralLanes(montage), true);
  // The edit's own mute takes the video's sound out of the mix, and so does a
  // GIF render, which has no sound at all.
  montage.clips[0].edit = { mute: true };
  assert.equal(mixesSeveralLanes(montage), false);
  montage.clips[0].edit = { output: 'gif' };
  assert.equal(mixesSeveralLanes(montage), false);
  montage.clips[0].edit = { output: 'mp4' };
  assert.equal(mixesSeveralLanes(montage), true);
});
