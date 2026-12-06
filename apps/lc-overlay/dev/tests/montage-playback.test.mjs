// Montage — lecture de la preview.
//
// La preview ne garde aucun état à elle : elle montre toujours le clip qui se
// trouve sous la tête de lecture du modèle. Ces tests protègent cette règle
// contre les cas où l'ancien éditeur se désynchronisait : suppression du seul
// clip, clip déplacé sous la tête, trou entre deux clips, fin du projet,
// chargement dépassé par un autre.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  addClip,
  addSource,
  addTrack,
  createMontage,
  findTrack,
  moveClip,
  previewClip,
  removeClip,
  splitClip,
  trimClip,
} from '../../web/app/views/editor/montage-model.js';
import { createMontagePlayback } from '../../web/app/views/editor/montage-playback.js';

function video(montage, itemId, durationSec) {
  return addSource(montage, { itemId, title: itemId, kind: 'video', durationSec, mediaUrl: `https://cdn/${itemId}.mp4` });
}

// Stand-in for the editor's <video>: it records what the controller asks and
// lets the test move the media clock by hand.
function fakePlayer({ slow = false } = {}) {
  const player = {
    shown: null,
    sourceTime: 0,
    playing: false,
    ended: false,
    pendingShows: [],
    shows: 0,
    seeks: 0,
    plays: 0,
    showResult: true,
    show(clip) {
      player.shows += 1;
      if (!slow) {
        player.shown = clip ? clip.id : null;
        return Promise.resolve(player.showResult);
      }
      return new Promise((resolve) => {
        player.pendingShows.push(() => {
          player.shown = clip ? clip.id : null;
          resolve(true);
        });
      });
    },
    seek(seconds) {
      player.seeks += 1;
      player.sourceTime = seconds;
      player.ended = false;
    },
    play() {
      player.plays += 1;
      player.playing = true;
    },
    pause() {
      player.playing = false;
    },
    time: () => player.sourceTime,
    isEnded: () => player.ended,
  };
  return player;
}

function setup(clips, { slow = false } = {}) {
  const montage = createMontage();
  const created = clips.map(([itemId, durationSec, start, inSec, outSec]) =>
    addClip(montage, { sourceId: video(montage, itemId, durationSec).id, track: 'video', start, inSec, outSec }),
  );
  let clock = 0;
  const player = fakePlayer({ slow });
  const updates = [];
  const playback = createMontagePlayback({
    montage,
    kind: 'video',
    player,
    now: () => clock,
    onUpdate: (update) => updates.push(update),
  });
  return {
    montage,
    clips: created,
    player,
    playback,
    updates,
    advance(ms) {
      clock += ms;
    },
  };
}

test('la preview montre le clip le plus haut et visible de son type', () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 10).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  assert.equal(previewClip(montage, 'video', 1).id, low.id);
  assert.equal(previewClip(montage, 'video', 3).id, high.id);
  high.hidden = true;
  assert.equal(previewClip(montage, 'video', 3).id, low.id);
  high.hidden = false;
  findTrack(montage, 'video', 1).hidden = true;
  assert.equal(previewClip(montage, 'video', 3).id, low.id);
  assert.equal(previewClip(montage, 'video', 11), null);
  assert.equal(previewClip(montage, 'audio', 1), null);
});

test('supprimer le seul clip vide la preview et arrête la lecture', async () => {
  const { montage, clips, player, playback } = setup([['a', 6, 0]]);
  await playback.seek(1);
  await playback.play();
  assert.equal(player.shown, clips[0].id);
  assert.equal(player.playing, true);

  removeClip(montage, clips[0].id);
  await playback.refresh();

  assert.equal(player.shown, null);
  assert.equal(player.playing, false);
  assert.equal(playback.isPlaying(), false);
  assert.equal(playback.activeClip(), null);
});

test('la preview suit le clip sous la tête de lecture', async () => {
  const { clips, player, playback } = setup([
    ['a', 6, 0],
    ['b', 8, null, 2, 6],
  ]);
  await playback.seek(1);
  assert.equal(player.shown, clips[0].id);
  assert.equal(player.sourceTime, 1);

  await playback.seek(7);
  assert.equal(player.shown, clips[1].id);
  // Clip b starts at 6 s on the timeline and at 2 s in its source.
  assert.equal(player.sourceTime, 3);
});

test('la lecture enchaîne le clip suivant à la fin du premier', async () => {
  const { clips, player, playback } = setup([
    ['a', 4, 0],
    ['b', 4, null],
  ]);
  await playback.seek(3);
  await playback.play();
  player.sourceTime = 4;
  await playback.tick();

  assert.equal(player.shown, clips[1].id);
  assert.equal(player.sourceTime, 0);
  assert.equal(player.playing, true);
  assert.equal(playback.time(), 4);
});

test('un trou entre deux clips se lit en noir puis reprend au clip suivant', async () => {
  const { clips, player, playback, advance } = setup([
    ['a', 2, 0],
    ['b', 2, 3],
  ]);
  await playback.seek(1.5);
  await playback.play();
  player.sourceTime = 2;
  await playback.tick();
  assert.equal(player.shown, null);
  assert.equal(playback.isPlaying(), true);

  advance(600);
  await playback.tick();
  assert.equal(player.shown, null);
  assert.ok(Math.abs(playback.time() - 2.6) < 1e-9);

  advance(500);
  await playback.tick();
  assert.equal(player.shown, clips[1].id);
  assert.equal(player.playing, true);
  assert.ok(Math.abs(player.sourceTime - 0.1) < 1e-9);
});

test('la fin du projet arrête la lecture, et relire repart du début', async () => {
  const { clips, player, playback } = setup([['a', 3, 0]]);
  await playback.seek(2);
  await playback.play();
  player.sourceTime = 3;
  player.ended = true;
  await playback.tick();
  assert.equal(playback.isPlaying(), false);
  assert.equal(player.playing, false);
  assert.equal(playback.time(), 3);
  // The last frame stays on stage rather than an empty preview.
  await playback.refresh();
  assert.equal(player.shown, clips[0].id);

  await playback.play();
  assert.equal(playback.time(), 0);
  assert.equal(player.shown, clips[0].id);
  assert.equal(player.sourceTime, 0);
  assert.equal(player.playing, true);
});

test('déplacer ou rogner le clip sous la tête recale l’image', async () => {
  const { montage, clips, player, playback } = setup([['a', 10, 0]]);
  await playback.seek(4);
  assert.equal(player.sourceTime, 4);

  moveClip(montage, clips[0].id, 1);
  await playback.refresh();
  assert.equal(player.sourceTime, 3);

  // The end comes back to 3.5 s on the timeline, before the head at 4 s: the
  // head follows the end of the project and the clip's last frame stays.
  trimClip(montage, clips[0].id, 'end', -7.5);
  await playback.refresh();
  assert.equal(playback.time(), 3.5);
  assert.equal(player.shown, clips[0].id);
  assert.ok(Math.abs(player.sourceTime - 2.49) < 1e-9);
});

test('un clip déplacé hors de la tête laisse la preview vide', async () => {
  const { montage, clips, player, playback } = setup([['a', 4, 0]]);
  await playback.seek(1);
  moveClip(montage, clips[0].id, 6);
  await playback.refresh();
  assert.equal(player.shown, null);
  assert.equal(playback.activeClip(), null);
});

test('seul le dernier chargement demandé est montré', async () => {
  const montage = createMontage();
  const first = addClip(montage, { sourceId: video(montage, 'a', 4).id, track: 'video', start: 0 });
  const second = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', start: 4 });
  const player = fakePlayer({ slow: true });
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });

  const toFirst = playback.seek(1);
  const toSecond = playback.seek(6);
  // The second clip loads first; the first one only answers afterwards and
  // must not drag the media back to its own second.
  player.pendingShows[1]();
  await toSecond;
  player.pendingShows[0]();
  await toFirst;

  assert.equal(playback.activeClip().id, second.id);
  assert.notEqual(playback.activeClip().id, first.id);
  assert.equal(player.sourceTime, 2);
});

test('la tête de lecture du modèle est la seule horloge', async () => {
  const { montage, playback } = setup([['a', 4, 0]]);
  await playback.seek(2.5);
  assert.equal(montage.playhead, 2.5);
  montage.playhead = 1;
  assert.equal(playback.time(), 1);
});

test('les passages retirés par l’outil Découper sont sautés pendant la lecture', async () => {
  const { clips, player, playback } = setup([
    ['a', 10, 0],
    ['b', 4, null],
  ]);
  // The clip's own cuts keep [0, 3] and [6, 8] of its source.
  player.keptFrom = (source) => (source <= 3 ? source : source < 6 ? 6 : source <= 8 ? source : null);
  await playback.seek(2);
  await playback.play();

  player.sourceTime = 4;
  await playback.tick();
  assert.equal(player.sourceTime, 6);
  assert.equal(player.shown, clips[0].id);

  player.sourceTime = 8.5;
  await playback.tick();
  assert.equal(player.shown, clips[1].id);
});

test('un clip édité à vitesse 2 avance à l’heure réelle et passe au suivant', async () => {
  const montage = createMontage();
  const source = video(montage, 'a', 10);
  const edited = addClip(montage, {
    sourceId: source.id,
    track: 'video',
    start: 0,
    inSec: 0,
    outSec: 10,
    edit: { speed: 2 },
  });
  const next = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', start: 5 });
  assert.ok(edited && next);
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });

  await playback.seek(1);
  // Two source seconds at 2x are one timeline second.
  assert.equal(player.sourceTime, 2);
  await playback.play();
  player.sourceTime = 3;
  await playback.tick();
  assert.equal(playback.time(), 1.5);

  player.sourceTime = 10;
  await playback.tick();
  assert.equal(player.shown, next.id);
  assert.equal(player.sourceTime, 0);
  assert.equal(playback.time(), 5);
});

test('chaque changement est annoncé avec le temps, l’état et le clip montré', async () => {
  const { clips, player, playback, updates } = setup([['a', 4, 0]]);
  await playback.seek(1);
  assert.deepEqual(updates.at(-1), { time: 1, playing: false, clip: clips[0] });
  await playback.toggle();
  assert.equal(updates.at(-1).playing, true);
  assert.equal(player.playing, true);
  await playback.toggle();
  assert.equal(updates.at(-1).playing, false);
  assert.equal(player.playing, false);
  assert.equal(playback.isPlaying(), false);
});

test('se déplacer sans lecture ne lance pas le média', async () => {
  const { player, playback } = setup([
    ['a', 4, 0],
    ['b', 4, null],
  ]);
  await playback.seek(1);
  await playback.seek(5);
  assert.equal(player.playing, false);
  assert.equal(playback.isPlaying(), false);
});

test('lire repart de la tête, sauf à la toute fin du projet', async () => {
  const { playback } = setup([['a', 4, 0]]);
  await playback.seek(2);
  await playback.play();
  assert.equal(playback.time(), 2);
});

test('une timeline vide ne se lit pas', async () => {
  const montage = createMontage();
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.play();
  assert.equal(playback.isPlaying(), false);
  assert.equal(player.playing, false);
});

test('un média illisible arrête la lecture et ne reste pas actif', async () => {
  const { player, playback } = setup([['a', 4, 0]]);
  player.showResult = false;
  await playback.play();
  assert.equal(playback.isPlaying(), false);
  assert.equal(playback.activeClip(), null);
  assert.equal(player.playing, false);
});

test('pendant un chargement, la tête de lecture ne bouge pas', async () => {
  const { player, playback, advance } = setup([['a', 4, 0]], { slow: true });
  const loading = playback.play();
  player.sourceTime = 3;
  advance(500);
  await playback.tick();
  assert.equal(playback.time(), 0);
  player.pendingShows.shift()();
  await loading;
  assert.equal(player.playing, true);
});

test('le même clip n’est chargé qu’une fois, et une petite dérive ne relance pas de seek', async () => {
  const { player, playback } = setup([['a', 10, 0]]);
  await playback.seek(4);
  await playback.refresh();
  assert.equal(player.shows, 1);
  const seeks = player.seeks;
  player.sourceTime = 4.02;
  await playback.refresh();
  assert.equal(player.seeks, seeks);
  player.sourceTime = 4.2;
  await playback.refresh();
  assert.equal(player.seeks, seeks + 1);
  assert.equal(player.sourceTime, 4);
});

test('la lecture normale ne provoque aucun seek', async () => {
  const { player, playback } = setup([['a', 10, 0]]);
  player.keptFrom = (source) => source;
  await playback.play();
  const seeks = player.seeks;
  const plays = player.plays;
  player.sourceTime = 2;
  await playback.tick();
  player.sourceTime = 2.01;
  await playback.tick();
  assert.equal(player.seeks, seeks);
  assert.equal(player.plays, plays);
  assert.equal(playback.time(), 2.01);
});

test('un clip fini à quelques millisecondes près passe au suivant', async () => {
  const { clips, player, playback } = setup([
    ['a', 4, 0],
    ['b', 4, null],
  ]);
  await playback.play();
  player.sourceTime = 3.995;
  await playback.tick();
  assert.equal(player.shown, clips[1].id);
  assert.equal(playback.time(), 4);
});

test('un média qui s’arrête avant la fin prévue du clip passe au suivant', async () => {
  const { clips, player, playback } = setup([
    ['a', 4, 0],
    ['b', 4, null],
  ]);
  await playback.play();
  player.sourceTime = 3.5;
  player.ended = true;
  await playback.tick();
  assert.equal(player.shown, clips[1].id);
});

test('un calque supérieur qui commence pendant la lecture prend la preview', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 10).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.play();
  assert.equal(player.shown, low.id);
  player.sourceTime = 2.1;
  await playback.tick();
  assert.equal(player.shown, high.id);
  assert.ok(Math.abs(player.sourceTime - 0.1) < 1e-9);
});

test('un éditeur audio montre les sons, jamais une vidéo posée sur une piste son', () => {
  const montage = createMontage();
  const song = addSource(montage, { itemId: 's', title: 's', kind: 'audio', durationSec: 5, mediaUrl: 'https://cdn/s.mp3' });
  const sound = addClip(montage, { sourceId: song.id, track: 'audio', start: 0 });
  const clipOfVideo = addClip(montage, { sourceId: video(montage, 'v', 5).id, track: 'audio', start: 6 });
  assert.ok(clipOfVideo);
  assert.equal(previewClip(montage, 'audio', 1).id, sound.id);
  assert.equal(previewClip(montage, 'video', 1), null);
  assert.equal(previewClip(montage, 'audio', 7), null);
  assert.equal(previewClip(montage, 'video', 7), null);
  // A hidden lane still sounds: hiding is about the picture.
  findTrack(montage, 'audio', 0).hidden = true;
  assert.equal(previewClip(montage, 'audio', 1).id, sound.id);
});

// The split rounds the cut to the millisecond, so a playhead set by a click
// rests a fraction of a millisecond before the right piece and yet shows it.
// Picking the left piece must still put it on stage: the tools edit the clip
// the stage shows, and it must be the one the user picked.
test('choisir le morceau gauche après une coupe le met sur la scène', async () => {
  const { montage, clips, player, playback } = setup([['a', 6, 0]]);
  await playback.seek(1.5238);
  const right = splitClip(montage, clips[0].id, 1.5238);
  await playback.refresh();
  assert.equal(player.shown, right.id);
  await playback.select(clips[0].id);
  assert.equal(player.shown, clips[0].id);
  assert.equal(playback.time(), 0);
});

test('choisir le clip déjà sur la scène ne déplace pas la tête', async () => {
  const { clips, player, playback } = setup([
    ['a', 4, 0],
    ['b', 4, null],
  ]);
  await playback.seek(5);
  await playback.select(clips[1].id);
  assert.equal(player.shown, clips[1].id);
  assert.equal(playback.time(), 5);
});

test('choisir un clip absent ou d’un autre type ne change rien', async () => {
  const { montage, clips, player, playback } = setup([['a', 4, 0]]);
  const sound = addSource(montage, { itemId: 's', title: 's', kind: 'audio', durationSec: 4, mediaUrl: 'https://cdn/s.mp3' });
  const voice = addClip(montage, { sourceId: sound.id, track: 'audio', start: 0 });
  await playback.seek(2);
  await playback.select(voice.id);
  await playback.select('clip-missing');
  assert.equal(player.shown, clips[0].id);
  assert.equal(playback.time(), 2);
});

// The thresholds are inclusive: a playhead exactly END_SEC before the end is
// already at the end (4 - 0.01 and 7.98 / 2 are exact in binary).
test('lire depuis exactement la fin du projet repart du début', async () => {
  const { playback } = setup([['a', 4, 0]]);
  await playback.seek(3.99);
  await playback.play();
  assert.equal(playback.time(), 0);
});

test('un média exactement au point de sortie moins la marge passe au suivant', async () => {
  const { clips, player, playback } = setup([
    ['a', 4, 0],
    ['b', 4, null],
  ]);
  await playback.play();
  player.sourceTime = 3.99;
  await playback.tick();
  assert.equal(player.shown, clips[1].id);
});

test('un clip accéléré arrivé exactement à la marge de fin arrête la lecture', async () => {
  const { clips, player, playback } = setup([['a', 8, 0]]);
  clips[0].edit = { speed: 2 };
  await playback.play();
  player.sourceTime = 7.98;
  await playback.tick();
  assert.equal(playback.isPlaying(), false);
  assert.equal(playback.time(), 4);
});

// --- Focus of a picked clip under an upper layer ---------------------------

// The tools edit what the stage shows. A clip covered by an upper layer must
// still be pickable: the focus keeps it on stage while the playhead stays
// inside it, without seeking when it is already there.
test('choisir un clip couvert le met sur la scène sans déplacer la tête', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 10).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(3);
  assert.equal(player.shown, high.id);

  await playback.select(low.id);
  assert.equal(player.shown, low.id);
  assert.equal(playback.time(), 3);

  // Starting the playback clears the focus and the upper clip comes back.
  await playback.play();
  assert.equal(player.shown, high.id);
});

// The focus ends for good when playback starts: pausing again with the
// playhead still inside the picked clip shows the upper layer.
test('après lecture puis pause, le clip couvert ne reprend pas la scène', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 10).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(3);
  await playback.select(low.id);
  assert.equal(player.shown, low.id);

  await playback.play();
  playback.pause();
  await playback.seek(3);
  assert.equal(player.shown, high.id);
});

// A pick during playback does not freeze the stage once paused either.
test('un clip choisi pendant la lecture ne prend pas le focus', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 10).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(3);
  await playback.play();
  await playback.select(low.id);
  playback.pause();
  await playback.seek(3);
  assert.equal(player.shown, high.id);
});

// The focus follows the editor's own lanes and media: a video editor ignores
// an audio-lane clip even cut from a video, an audio editor ignores a clip
// whose source is a video, and hiding only concerns pictures.
test('le focus ne prend que les clips que cet éditeur peut montrer', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  addTrack(montage, 'audio');
  addTrack(montage, 'audio');
  const film = video(montage, 'a', 10);
  const song = addSource(montage, { itemId: 's', title: 's', kind: 'audio', durationSec: 10, mediaUrl: 'https://cdn/s.mp3' });
  const picture = addClip(montage, { sourceId: film.id, track: 'video', layer: 0, start: 0 });
  const filmSound = addClip(montage, { sourceId: film.id, track: 'audio', layer: 0, start: 4 });
  const low = addClip(montage, { sourceId: song.id, track: 'audio', layer: 1, start: 0 });
  const high = addClip(montage, { sourceId: song.id, track: 'audio', layer: 2, start: 0 });

  const player = fakePlayer();
  const videoPlayback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await videoPlayback.seek(1);
  await videoPlayback.select(filmSound.id);
  assert.equal(player.shown, picture.id);
  assert.equal(videoPlayback.time(), 1);

  const sound = fakePlayer();
  const audioPlayback = createMontagePlayback({ montage, kind: 'audio', player: sound, now: () => 0 });
  await audioPlayback.seek(1);
  assert.equal(sound.shown, high.id);
  await audioPlayback.select(filmSound.id);
  assert.equal(sound.shown, high.id);
  // Not a clip of this editor: the playhead stays where it was.
  assert.equal(audioPlayback.time(), 1);
  // A hidden flag on a sound does not stop it from taking the focus.
  low.hidden = true;
  await audioPlayback.select(low.id);
  assert.equal(sound.shown, low.id);
});

test('le focus tombe quand la tête sort du clip choisi', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 4).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(3);
  await playback.select(low.id);
  assert.equal(player.shown, low.id);
  // It was already inside the clip: the playhead must not jump to its start.
  assert.equal(playback.time(), 3);

  await playback.seek(5);
  assert.equal(player.shown, high.id);
  // Coming back inside the clip does not restore a focus that ended.
  await playback.seek(3);
  assert.equal(player.shown, high.id);
});

test('un clip masqué ou sur une piste masquée ne prend pas le focus', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 4).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(1);
  assert.equal(player.shown, low.id);

  high.hidden = true;
  await playback.select(high.id);
  assert.equal(player.shown, low.id);
  // Selecting it did not seek to its start either.
  assert.equal(playback.time(), 1);

  high.hidden = false;
  findTrack(montage, 'video', 1).hidden = true;
  await playback.select(high.id);
  assert.equal(player.shown, low.id);
  assert.equal(playback.time(), 1);
});

test('choisir un clip hors de la tête l’amène à son début', async () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: video(montage, 'a', 4).id, track: 'video', layer: 0, start: 0 });
  addClip(montage, { sourceId: video(montage, 'b', 4).id, track: 'video', layer: 1, start: 2 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(5.5);
  await playback.select(low.id);
  assert.equal(playback.time(), 0);
  assert.equal(player.shown, low.id);
});

test('choisir un clip son dans l’éditeur vidéo ne touche ni la scène ni la tête', async () => {
  const montage = createMontage();
  const videoClip = addClip(montage, { sourceId: video(montage, 'a', 4).id, track: 'video', start: 0 });
  const song = addSource(montage, { itemId: 's', title: 's', kind: 'audio', durationSec: 4, mediaUrl: 'https://cdn/s.mp3' });
  const sound = addClip(montage, { sourceId: song.id, track: 'audio', start: 0 });
  const player = fakePlayer();
  const playback = createMontagePlayback({ montage, kind: 'video', player, now: () => 0 });
  await playback.seek(1);
  assert.equal(player.shown, videoClip.id);
  await playback.select(sound.id);
  assert.equal(player.shown, videoClip.id);
  assert.equal(playback.time(), 1);
  // Moving the sound elsewhere still works on the timeline model.
  assert.equal(moveClip(montage, sound.id, 2), true);
});

// --- Aperçu mixé : l'horloge Web Audio mène la lecture ------------------------
//
// Quand le mix de toutes les pistes est prêt, c'est lui qui joue le son et son
// horloge qui fait avancer la tête ; l'élément média ne fait plus que suivre
// l'image (muet). Sans mix prêt, la lecture garde son comportement d'origine.

// Stand-in for montage-mix.js: the test sets the mix clock by hand.
function fakeMix({ ready = true } = {}) {
  const mix = {
    isReady: ready,
    clock: 0,
    starts: [],
    stops: 0,
    on: false,
    play(projectSec) {
      if (!mix.isReady) {
        return false;
      }
      mix.starts.push(projectSec);
      mix.clock = projectSec;
      mix.on = true;
      return true;
    },
    stop() {
      mix.stops += 1;
      mix.on = false;
    },
    time: () => mix.clock,
    running: () => mix.on,
  };
  return mix;
}

function mixedSetup(clips, { ready = true, slow = false } = {}) {
  const montage = createMontage();
  const created = clips.map(([itemId, durationSec, start, inSec, outSec]) =>
    addClip(montage, { sourceId: video(montage, itemId, durationSec).id, track: 'video', start, inSec, outSec }),
  );
  let clock = 0;
  const player = fakePlayer({ slow });
  const mix = fakeMix({ ready });
  const playback = createMontagePlayback({ montage, kind: 'video', player, mix, now: () => clock });
  return {
    montage,
    clips: created,
    player,
    mix,
    playback,
    advance(ms) {
      clock += ms;
    },
  };
}

test('un mix prêt part de la tête de lecture et la fait avancer', async () => {
  const { player, mix, playback } = mixedSetup([['a', 10, 0]]);
  await playback.seek(2);
  await playback.play();
  assert.deepEqual(mix.starts, [2]);
  assert.equal(player.playing, true, 'l’image suit toujours la lecture');

  // The media element lags behind: the mix clock wins.
  player.sourceTime = 2.03;
  mix.clock = 3.5;
  await playback.tick();
  assert.equal(playback.time(), 3.5);
  // The picture is pulled back onto the mix clock.
  assert.equal(player.sourceTime, 3.5);
});

test('une petite avance de l’image sur le mix ne provoque pas de seek', async () => {
  const { player, mix, playback } = mixedSetup([['a', 10, 0]]);
  await playback.play();
  const seeks = player.seeks;
  mix.clock = 1;
  player.sourceTime = 1.04;
  await playback.tick();
  assert.equal(player.seeks, seeks);
  assert.equal(playback.time(), 1);
});

test('une dérive de 50 ms tout juste reste tolérée', async () => {
  const { player, mix, playback } = mixedSetup([['a', 10, 0]]);
  await playback.play();
  const seeks = player.seeks;
  mix.clock = 0;
  player.sourceTime = 0.05;
  await playback.tick();
  assert.equal(player.seeks, seeks);
});

test('mettre en pause arrête le mix', async () => {
  const { mix, playback } = mixedSetup([['a', 10, 0]]);
  await playback.play();
  playback.pause();
  assert.equal(mix.on, false);
  assert.equal(mix.stops, 1);
});

test('chercher pendant la lecture relance le mix au nouvel endroit', async () => {
  const { mix, playback } = mixedSetup([['a', 10, 0]]);
  await playback.play();
  await playback.seek(6);
  assert.deepEqual(mix.starts, [0, 6]);
  // Seeking while paused leaves the mix alone.
  playback.pause();
  await playback.seek(1);
  assert.deepEqual(mix.starts, [0, 6]);
});

test('un changement de la frise pendant la lecture est rendu au mix', async () => {
  const { montage, clips, mix, playback } = mixedSetup([['a', 10, 0]]);
  await playback.play();
  mix.clock = 2;
  await playback.tick();
  moveClip(montage, clips[0].id, 1);
  await playback.refresh();
  // The mix decides itself whether the change needs new pieces.
  assert.deepEqual(mix.starts, [0, 2]);
});

test('pendant le chargement d’un clip, le mix continue de faire avancer la tête', async () => {
  const { player, mix, playback } = mixedSetup(
    [
      ['a', 2, 0],
      ['b', 4, null],
    ],
    { slow: true },
  );
  const starting = playback.play();
  player.pendingShows.shift()();
  await starting;
  mix.clock = 2.5;
  const ticking = playback.tick();
  // The second clip is loading: the head still follows the mix.
  assert.equal(playback.time(), 2.5);
  mix.clock = 2.7;
  const seeks = player.seeks;
  await playback.tick();
  assert.equal(playback.time(), 2.7);
  assert.equal(player.seeks, seeks, 'un clip en chargement n’est pas recalé sur le mix');
  player.pendingShows.shift()();
  await ticking;
  assert.equal(mix.stops, 0, 'le changement de clip ne coupe pas le son');
});

test('la fin du projet arrête aussi le mix', async () => {
  const { mix, playback } = mixedSetup([['a', 3, 0]]);
  await playback.play();
  mix.clock = 3;
  await playback.tick();
  assert.equal(playback.isPlaying(), false);
  assert.equal(mix.on, false);
  assert.equal(playback.time(), 3);
});

test('sans mix prêt, l’élément média reste l’horloge', async () => {
  const { player, mix, playback } = mixedSetup([['a', 10, 0]], { ready: false });
  await playback.play();
  assert.deepEqual(mix.starts, []);
  player.sourceTime = 1.5;
  mix.clock = 7;
  await playback.tick();
  assert.equal(playback.time(), 1.5);
});

test('un clip illisible atteint pendant la lecture coupe le son déjà lancé', async () => {
  const { player, mix, playback } = mixedSetup([
    ['a', 2, 0],
    ['b', 4, null],
  ]);
  await playback.play();
  assert.equal(mix.on, true);
  // The next clip cannot be read: the playback stops, and so must its sound.
  player.showResult = false;
  mix.clock = 2.5;
  await playback.tick();
  assert.equal(playback.isPlaying(), false);
  assert.equal(mix.on, false, 'le mix ne continue pas seul après l’arrêt');
});

test('lire depuis un trou de la frise donne le son au mix', async () => {
  // Clip b starts at 4 s: from 2 s to 4 s no picture plays, but the other
  // lanes may still sound, so the mix keeps the clock.
  const { montage, mix, playback } = mixedSetup([['a', 2, 0]]);
  addClip(montage, { sourceId: video(montage, 'b', 2).id, track: 'video', start: 4 });
  await playback.seek(3);
  await playback.play();
  assert.deepEqual(mix.starts, [3]);
  mix.clock = 3.4;
  await playback.tick();
  assert.equal(playback.time(), 3.4);
  // A change of the timeline in the gap is handed to the mix too.
  await playback.refresh();
  assert.deepEqual(mix.starts, [3, 3.4]);
});
