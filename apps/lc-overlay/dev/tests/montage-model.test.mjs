// Montage — règles de pose et recette envoyée au serveur.
//
// Ce fichier protège ce que l'UI ne peut pas prouver seule : deux clips ne se
// chevauchent jamais sur une même piste, une découpe ne sort pas de la source,
// et la recette n'envoie que les médias réellement utilisés, dans l'ordre des
// indices qu'elle référence. Le rendu ffmpeg s'appuie sur ces invariants.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  MAX_CLIPS,
  MAX_LAYERS,
  MAX_PROJECT_SEC,
  MAX_SOURCES,
  MAX_TRACKS,
  MIN_PROJECT_SEC,
  activeClips,
  addClip,
  addSource,
  addTrack,
  buildComposePayload,
  clipDuration,
  clipEnd,
  clipProjectTime,
  clipSourceTime,
  createMontage,
  findTrack,
  isWholeSourceClip,
  montageFileKind,
  montageTooLong,
  moveClip,
  previewClip,
  projectDuration,
  removeClip,
  setClipEdit,
  sourceFromItem,
  splitAt,
  splitClip,
  swapClips,
  trackId,
  trimClip,
} from '../../web/app/views/editor/montage-model.js';

function videoSource(montage, { id = 'video-1', duration = 20, title = 'Vidéo' } = {}) {
  return addSource(montage, {
    itemId: id,
    title,
    kind: 'video',
    durationSec: duration,
    mediaUrl: `https://overlay.test/${id}.mp4`,
  });
}

function audioSource(montage, { id = 'audio-1', duration = 12, title = 'Son' } = {}) {
  return addSource(montage, {
    itemId: id,
    title,
    kind: 'audio',
    durationSec: duration,
    mediaUrl: `https://overlay.test/${id}.mp3`,
  });
}

test('une source sans fichier lisible est refusée', () => {
  const montage = createMontage();
  assert.equal(addSource(montage, { itemId: 'x', title: 'x', kind: 'video', durationSec: 4 }), null);
  assert.equal(montage.sources.length, 0);
});

test('un item du board devient une source, avec l’URL signée de l’item', () => {
  const source = sourceFromItem({
    id: 'item-1',
    title: 'Chat qui tombe',
    mediaUrl: 'https://overlay.test/item-1.mp4?sig=x',
    media: { kind: 'video', durationSec: 6 },
  });
  assert.deepEqual(source, {
    itemId: 'item-1',
    title: 'Chat qui tombe',
    kind: 'video',
    durationSec: 6,
    mediaUrl: 'https://overlay.test/item-1.mp4?sig=x',
  });
  assert.equal(sourceFromItem({ id: 'item-2', mediaUrl: 'https://overlay.test/a.mp3', media: { kind: 'audio' } }).kind, 'audio');
});

test('une image, un item sans URL ou un item absent ne deviennent pas des sources', () => {
  assert.equal(sourceFromItem({ id: 'image', mediaUrl: 'https://overlay.test/a.jpg', media: { kind: 'image' } }), null);
  assert.equal(sourceFromItem({ id: 'no-url', media: { kind: 'video' } }), null);
  assert.equal(sourceFromItem({ id: 'no-media', mediaUrl: 'https://overlay.test/a.mp4' }), null);
  assert.equal(sourceFromItem(null), null);
});

test('les clips se posent bout à bout, jamais l’un sur l’autre', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const first = addClip(montage, { sourceId: source.id, track: 'video' });
  const second = addClip(montage, { sourceId: source.id, track: 'video' });
  assert.equal(first.start, 0);
  assert.equal(second.start, clipEnd(first));
  assert.equal(projectDuration(montage), 40);

  // Move the second clip onto the first: refused, the clip keeps its place.
  assert.equal(moveClip(montage, second.id, 0), false);
  assert.equal(second.start, clipEnd(first));
});

test('un clip vidéo ne se pose pas sur la piste audio et inversement', () => {
  const montage = createMontage();
  const video = videoSource(montage);
  const audio = audioSource(montage);
  assert.equal(addClip(montage, { sourceId: audio.id, track: 'video' }), null);
  assert.ok(addClip(montage, { sourceId: video.id, track: 'audio' }));
  // Video into A1 is the extracted soundtrack: it stays a valid A1 clip.
  assert.equal(montage.clips.length, 1);
  assert.equal(montage.clips[0].track, 'audio');
});

test('un clip reste borné à la durée connue de sa source', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', outSec: 99 });
  assert.equal(clip.out, 10);
  assert.equal(addClip(montage, { sourceId: source.id, track: 'audio', inSec: 10 }), null);
});

test('un média sans durée connue ne peut pas être posé', () => {
  const montage = createMontage();
  const source = addSource(montage, {
    itemId: 'unknown',
    title: 'Sans durée',
    kind: 'video',
    durationSec: 0,
    mediaUrl: 'https://overlay.test/unknown.mp4',
  });
  assert.ok(source);
  assert.equal(addClip(montage, { sourceId: source.id, track: 'video' }), null);
  assert.equal(montage.clips.length, 0);
});

test('la découpe garde la somme des durées et les temps source', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 2, inSec: 1, outSec: 7 });
  assert.equal(clipDuration(clip), 6);

  const right = splitClip(montage, clip.id, 5);
  assert.ok(right);
  assert.equal(clipDuration(clip) + clipDuration(right), 6);
  assert.equal(clip.out, 1 + (5 - 2));
  assert.equal(right.in, clip.out);
  assert.equal(right.start, 5);
  assert.equal(projectDuration(montage), 8);
});

test('une coupe trop près d’un bord ne crée pas de clip fantôme', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const clip = addClip(montage, { sourceId: source.id, track: 'video' });
  assert.equal(splitClip(montage, clip.id, 0.01), null);
  assert.equal(montage.clips.length, 1);
});

test('la découpe au playhead coupe toutes les pistes qui le traversent', () => {
  const montage = createMontage();
  const video = videoSource(montage);
  const audio = audioSource(montage);
  addClip(montage, { sourceId: video.id, track: 'video' });
  addClip(montage, { sourceId: audio.id, track: 'audio' });
  const created = splitAt(montage, 5);
  assert.equal(created.length, 2);
  assert.equal(montage.clips.length, 4);
});

test('la poignée de fin ne dépasse pas la source ni le clip suivant', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 30 });
  const first = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  const second = addClip(montage, { sourceId: source.id, track: 'video', start: 4, outSec: 6 });

  // Extending the first clip would cover the second one: refused.
  assert.equal(trimClip(montage, first.id, 'end', 1), false);
  assert.equal(first.out, 4);
  // And it cannot become shorter than the minimum either.
  assert.equal(trimClip(montage, first.id, 'end', -10), false);
  assert.equal(clipEnd(second), 10);
  // Shrinking it leaves the neighbour untouched.
  assert.equal(trimClip(montage, first.id, 'end', -1), true);
  assert.equal(first.out, 3);
  assert.equal(clipEnd(second), 10);
});

test('la poignée de début ne descend pas sous zéro', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 30 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 1, inSec: 1, outSec: 8 });
  assert.equal(trimClip(montage, clip.id, 'start', -2), false);
  assert.equal(clip.start, 1);
  assert.ok(trimClip(montage, clip.id, 'start', 0.5));
  assert.equal(clip.start, 1.5);
  assert.equal(clip.in, 1.5);
});

test('la recette ne référence que les médias utilisés et remappe les indices', () => {
  const montage = createMontage();
  const unused = videoSource(montage, { id: 'unused' });
  const video = videoSource(montage, { id: 'video', duration: 15, title: 'Image' });
  const audio = audioSource(montage, { id: 'audio', duration: 8, title: 'Musique' });
  addClip(montage, { sourceId: audio.id, track: 'audio', start: 0 });
  addClip(montage, { sourceId: video.id, track: 'video', start: 1.23456 });

  const payload = buildComposePayload(montage, { title: 'Essai' });
  assert.ok(payload);
  assert.equal(unused.itemId, 'unused');
  assert.deepEqual(payload.sources, ['audio', 'video']);
  assert.deepEqual(
    payload.recipe.clips.map((clip) => clip.source),
    [0, 1],
  );
  // The server picks the canvas from the first video clip: the recipe has no
  // size of its own, only the clips and whether to level the mixed sound.
  assert.deepEqual(Object.keys(payload.recipe), ['clips', 'normalize']);
  assert.equal(payload.recipe.normalize, true, 'le son de la vidéo et la musique sont mixés');
  assert.equal(payload.mediaKind, 'video');
  // The model keeps times on the millisecond: the recipe carries that exact,
  // readable number, the one the model checked.
  assert.equal(payload.recipe.clips[1].startSec, 1.235);
});

test('un montage seulement audio sort en audio', () => {
  const montage = createMontage();
  const audio = audioSource(montage);
  addClip(montage, { sourceId: audio.id, track: 'audio' });
  const payload = buildComposePayload(montage, { title: 'Podcast' });
  assert.equal(payload.mediaKind, 'audio');
  assert.equal('canvasWidth' in payload.recipe, false);
  assert.equal('canvasHeight' in payload.recipe, false);
});

test('un montage vide n’a pas de recette', () => {
  const montage = createMontage();
  assert.equal(buildComposePayload(montage), null);
});

test('supprimer un clip libère sa place', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const first = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  addClip(montage, { sourceId: source.id, track: 'video', start: 4, outSec: 8 });
  assert.equal(removeClip(montage, first.id), true);
  const moved = montage.clips[0];
  assert.equal(moveClip(montage, moved.id, 0), true);
  assert.equal(moved.start, 0);
  assert.equal(projectDuration(montage), 8);
});

test('un montage ne dépasse pas le nombre de clips du serveur', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 3600 });
  for (let index = 0; index < MAX_CLIPS; index += 1) {
    assert.ok(addClip(montage, { sourceId: source.id, track: 'video', start: index, outSec: 0.5 }));
  }
  assert.equal(montage.clips.length, MAX_CLIPS);
  assert.equal(addClip(montage, { sourceId: source.id, track: 'audio', start: 0, outSec: 0.5 }), null);
  assert.equal(splitClip(montage, montage.clips[0].id, 0.25), null);
  assert.equal(splitAt(montage, 0.25).length, 0);
});

// A media longer than the server's hour is placed whole and stays editable:
// alone and untouched it saves through the classic edit, which has no length
// limit. Only a montage past the hour is flagged, for the editor to block its
// export (the compose job would refuse it).
test('un média de plus d’une heure se pose entier ; seul un montage de plus d’une heure est signalé', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: MAX_PROJECT_SEC + 300 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video' });
  assert.ok(clip, 'un média de 65 min se pose');
  assert.equal(clipEnd(clip), MAX_PROJECT_SEC + 300);
  assert.equal(isWholeSourceClip(montage, clip), true, 'il reste un clip entier');
  assert.equal(montageTooLong(montage), true);
  // The limit itself is allowed: a montage of exactly one hour exports.
  assert.equal(trimClip(montage, clip.id, 'end', -300), true);
  assert.equal(projectDuration(montage), MAX_PROJECT_SEC);
  assert.equal(montageTooLong(montage), false);
  assert.equal(trimClip(montage, clip.id, 'end', 0.001), true);
  assert.equal(montageTooLong(montage), true, 'une milliseconde de trop');
  // A clip placed after the hour is accepted, not squeezed in.
  const late = addClip(montage, { sourceId: source.id, track: 'audio', start: MAX_PROJECT_SEC + 10, outSec: 1 });
  assert.ok(late);
  assert.equal(late.start, MAX_PROJECT_SEC + 10);
});

test('deux pistes vidéo se superposent, mais pas sur le même calque', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const second = addTrack(montage, 'video');
  assert.ok(second);
  assert.equal(trackId(second), 'V2');
  assert.equal(findTrack(montage, 'video', 1), second);
  assert.ok(addClip(montage, { sourceId: source.id, track: 'video', layer: 0, start: 0, outSec: 4 }));
  // Same instant, other layer: the upper picture is allowed.
  assert.ok(addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 0, outSec: 4 }));
  // Same instant, same layer: still refused.
  assert.equal(addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 1, outSec: 3 }), null);
  const active = activeClips(montage, 1);
  assert.equal(active.length, 2);
  assert.equal(active[0].layer, 0);
  assert.equal(active[1].layer, 1);
});

test('le montage accepte huit calques par type, comme le serveur', () => {
  const montage = createMontage();
  for (let layer = 1; layer < MAX_LAYERS; layer += 1) {
    assert.ok(addTrack(montage, 'video'), `calque vidéo ${layer + 1}`);
    assert.ok(addTrack(montage, 'audio'), `calque audio ${layer + 1}`);
  }
  assert.equal(montage.tracks.length, MAX_TRACKS);
  assert.equal(addTrack(montage, 'video'), null);
  assert.equal(addTrack(montage, 'audio'), null);
});

test('glisser un clip sur un autre les échange', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 30 });
  const first = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  const second = addClip(montage, { sourceId: source.id, track: 'video', start: 4, outSec: 6 });
  assert.ok(first && second);
  assert.equal(swapClips(montage, first.id, second.id), true);
  // The longer clip (6 s) takes the first slot (0–6); the 4 s one is pushed
  // after it (6–10), instead of overlapping or being refused.
  assert.equal(second.start, 0);
  assert.equal(first.start, 6);
  assert.equal(projectDuration(montage), 10);
  assert.equal(montage.selectedClipId, second.id);
});

test('la recette transmet les calques, le mute et le masquage', () => {
  const montage = createMontage();
  const video = videoSource(montage, { duration: 8 });
  const audio = audioSource(montage, { duration: 8 });
  const upper = addTrack(montage, 'video');
  upper.hidden = true;
  montage.tracks.find((track) => track.kind === 'audio').muted = true;
  addClip(montage, { sourceId: video.id, track: 'video', layer: 0, start: 0, outSec: 4 });
  addClip(montage, { sourceId: video.id, track: 'video', layer: 1, start: 0, outSec: 4 });
  addClip(montage, { sourceId: audio.id, track: 'audio', layer: 0, start: 0, outSec: 4 });

  const payload = buildComposePayload(montage);
  const top = payload.recipe.clips.find((clip) => clip.layer === 1 && clip.track === 'video');
  const music = payload.recipe.clips.find((clip) => clip.track === 'audio');
  assert.equal(top.hidden, true);
  assert.equal(top.muted, false);
  assert.equal(music.muted, true);
  assert.equal(music.hidden, false);
  assert.equal(payload.mediaKind, 'video');
});

test('un média importé pour le montage est envoyé comme source temporaire', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 6 });
  // The upload route answers `upload:<sourceId>`; the board never receives it.
  source.itemId = 'upload:6a1f4c0e-0000-4000-8000-000000000001';
  addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  const payload = buildComposePayload(montage);
  assert.deepEqual(payload.sources, [source.itemId]);
});

test('la recette d’un clip part avec ce clip et reste isolée', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const edit = { crop: { x: 0.1, y: 0.2, width: 0.5, height: 0.5 }, fades: { in: 0.5, out: 0.5 } };
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 8, edit });
  assert.ok(clip);
  edit.crop.x = 0.9;
  assert.equal(clip.edit.crop.x, 0.1, 'la recette du clip est une copie');
  const payload = buildComposePayload(montage);
  assert.deepEqual(payload.recipe.clips[0].edit, {
    crop: { x: 0.1, y: 0.2, width: 0.5, height: 0.5 },
    fades: { in: 0.5, out: 0.5 },
  });
});

test('setClipEdit remplace ou retire la recette, et une découpe la conserve', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 8 });
  assert.equal(buildComposePayload(montage).recipe.clips[0].edit, null);
  assert.equal(setClipEdit(montage, clip.id, { speed: 2 }), true);
  assert.deepEqual(buildComposePayload(montage).recipe.clips[0].edit, { speed: 2 });
  // The edit halves the clip: 4 s on the timeline, so the cut goes at 2 s.
  const right = splitClip(montage, clip.id, 2);
  assert.ok(right);
  assert.deepEqual(right.edit, { speed: 2 });
  // Removing the edit of the left piece would make it cover the right one:
  // the right piece is the one that can lose it without moving.
  assert.equal(setClipEdit(montage, clip.id, null), false);
  assert.equal(setClipEdit(montage, right.id, null), true);
  assert.equal(findClipEdit(montage, right.id), null);
});

function findClipEdit(montage, id) {
  return montage.clips.find((clip) => clip.id === id).edit;
}


test('un clip garde sa source entière tant qu’on ne le déplace, ne le rogne ni ne le règle', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', outSec: 20 });
  assert.equal(isWholeSourceClip(montage, clip), true);

  clip.in = 1;
  assert.equal(isWholeSourceClip(montage, clip), false);

  const second = createMontage();
  const secondSource = videoSource(second, { duration: 20 });
  const edited = addClip(second, { sourceId: secondSource.id, track: 'video', outSec: 20 });
  // The tools' own recipe (crop, colours...) is the classic edit of that one
  // media: it can still replace the original, so it is not a montage.
  setClipEdit(second, edited.id, { crop: { x: 0, y: 0, width: 1, height: 1 } });
  assert.equal(isWholeSourceClip(second, edited), true);
  edited.muted = true;
  assert.equal(isWholeSourceClip(second, edited), false);

  const layered = createMontage();
  addTrack(layered, 'video');
  const layeredSource = videoSource(layered, { duration: 20 });
  const highLayer = addClip(layered, { sourceId: layeredSource.id, track: 'video', layer: 1, outSec: 20 });
  assert.ok(highLayer);
  assert.equal(isWholeSourceClip(layered, highLayer), false);

  // Each placement setting on its own turns the clip into a montage.
  const changes = [
    (target) => { target.start = 1; },
    (target) => { target.out = 19; },
    (target) => { target.speed = 2; },
    (target) => { target.volume = 0.5; },
    (target) => { target.hidden = true; },
  ];
  for (const change of changes) {
    const single = createMontage();
    const singleSource = videoSource(single, { duration: 20 });
    const target = addClip(single, { sourceId: singleSource.id, track: 'video', outSec: 20 });
    assert.equal(isWholeSourceClip(single, target), true);
    change(target);
    assert.equal(isWholeSourceClip(single, target), false);
  }
  assert.equal(isWholeSourceClip(createMontage(), null), false);
});

test('le temps projet d’un clip suit sa découpe et sa vitesse', () => {
  const clip = { start: 5, in: 2, out: 8, speed: 2 };
  assert.equal(clipDuration(clip), 3);
  assert.equal(clipSourceTime(clip, 6), 4);
  assert.equal(clipProjectTime(clip, 4), 6);
  assert.equal(clipSourceTime(clip, 8), 8);
  assert.equal(clipProjectTime(clip, 8), 8);
});

test('une édition à vitesse 2 divise par deux la durée du clip', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'video',
    start: 0,
    outSec: 10,
    edit: { speed: 2 },
  });
  assert.ok(clip);
  assert.equal(clipDuration(clip), 5);
  assert.equal(clipEnd(clip), 5);
  assert.equal(projectDuration(montage), 5);
  assert.equal(clipSourceTime(clip, 2.5), 5);
  assert.equal(clipProjectTime(clip, 5), 2.5);
});

test('les passages gardés par une édition décident de la durée du clip', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'video',
    start: 0,
    inSec: 0,
    outSec: 8,
    edit: { segments: [[0, 2], [5, 8]] },
  });
  assert.ok(clip);
  // 2 s + 3 s are kept, the 2..5 cut is skipped.
  assert.equal(clipDuration(clip), 5);
  assert.equal(clipProjectTime(clip, 6.5), 3.5);
  assert.equal(clipSourceTime(clip, 1.5), 1.5);
  // The end of the first kept range is the start of the next one, never the
  // first second of the cut.
  assert.equal(clipSourceTime(clip, 2), 5);
  assert.equal(clipSourceTime(clip, 3.5), 6.5);
  assert.equal(clipSourceTime(clip, 2.25), 5.25);
});

test('couper un clip édité garde la longueur totale', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20 });
  const clip = addClip(montage, {
    sourceId: source.id,
    track: 'video',
    start: 0,
    inSec: 0,
    outSec: 12,
    edit: { segments: [[0, 4], [8, 12]] },
  });
  assert.equal(clipDuration(clip), 8);
  const right = splitClip(montage, clip.id, 6);
  assert.ok(right);
  assert.deepEqual([clip.out, right.in, right.start], [10, 10, 6]);
  assert.equal(clipDuration(clip), 6);
  assert.equal(clipDuration(right), 2);
  assert.equal(clipDuration(clip) + clipDuration(right), 8);
  assert.deepEqual(right.edit, clip.edit);
});

test('setClipEdit refuse une édition qui ferait chevaucher le clip suivant', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20 });
  const first = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  const second = addClip(montage, { sourceId: source.id, track: 'video', start: 4, outSec: 2 });
  assert.ok(first && second);
  const before = JSON.stringify(montage);
  // 4 s at half speed lasts 8 s and would cover the neighbour: refused whole.
  assert.equal(setClipEdit(montage, first.id, { speed: 0.5 }), false);
  assert.equal(JSON.stringify(montage), before);
  // A cut that keeps one second leaves the neighbour alone.
  assert.equal(setClipEdit(montage, first.id, { segments: [[0, 1]] }), true);
  assert.equal(clipDuration(first), 1);
  assert.equal(second.start, 4);
});

test('un clip édité trop court pour le rendu est refusé', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 1 });
  assert.equal(
    addClip(montage, {
      sourceId: source.id,
      track: 'video',
      inSec: 0,
      outSec: 0.1,
      edit: { speed: 4 },
    }),
    null,
  );
  assert.equal(montage.clips.length, 0);
});

test('le clip le plus haut sous la tête est celui que la lecture suit', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const low = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  addTrack(montage, 'video');
  const high = addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 0, outSec: 4 });
  assert.equal(previewClip(montage, 'video', 1).id, high.id);
  assert.equal(previewClip(montage, 'video', 5), null);
  assert.equal(previewClip(montage, 'audio', 1), null);
  removeClip(montage, high.id);
  assert.equal(previewClip(montage, 'video', 1).id, low.id);
});

// Placement and recipe rules, one test per rule, down to the edge cases that
// the mutation run showed untested.

test('un montage neuf a une piste vidéo et une piste son, visibles, audibles, à 100 % et sans nom', () => {
  assert.deepEqual(createMontage(), {
    sources: [],
    clips: [],
    tracks: [
      { kind: 'video', layer: 0, muted: false, hidden: false, solo: false, volume: 1, label: '' },
      { kind: 'audio', layer: 0, muted: false, hidden: false, solo: false, volume: 1, label: '' },
    ],
    playhead: 0,
    selectedClipId: null,
  });
  const montage = createMontage();
  assert.equal(trackId(findTrack(montage, 'audio', 0)), 'A1');
  assert.equal(trackId(addTrack(montage, 'audio')), 'A2');
  assert.equal(addTrack(montage, 'image'), null);
  assert.equal(montage.tracks.length, 3);
});

test('un item sans identifiant ni titre garde des valeurs neutres', () => {
  const source = sourceFromItem({ mediaUrl: 'https://overlay.test/a.mp4', media: { kind: 'video' } });
  assert.equal(source.itemId, '');
  assert.equal(source.title, 'Média');
  assert.equal(source.durationSec, 0);
  const titled = sourceFromItem({ id: 'x', mediaUrl: 'https://overlay.test/a.mp4', media: { kind: 'video', title: 'Du média' } });
  assert.equal(titled.title, 'Du média');
});

test('une source garde son titre, sinon « Média », et exige un item', () => {
  const montage = createMontage();
  assert.equal(videoSource(montage, { title: 'Chute' }).title, 'Chute');
  assert.equal(videoSource(montage, { title: '' }).title, 'Média');
  assert.equal(addSource(montage, { title: 'x', kind: 'video', durationSec: 4, mediaUrl: 'https://overlay.test/x.mp4' }), null);
  assert.equal(montage.sources.length, 2);
  assert.notEqual(montage.sources[0].id, montage.sources[1].id);
});

test('le chutier s’arrête à la limite de sources du serveur', () => {
  const montage = createMontage();
  for (let index = 0; index < MAX_SOURCES; index += 1) {
    assert.ok(videoSource(montage, { id: `video-${index}` }));
  }
  assert.equal(videoSource(montage, { id: 'one-too-many' }), null);
  assert.equal(montage.sources.length, MAX_SOURCES);
});

test('un clip se pose par défaut sur V1, et jamais sur une piste ou une source absente', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const clip = addClip(montage, { sourceId: source.id });
  assert.equal(clip.track, 'video');
  assert.equal(clip.layer, 0);
  assert.equal(addClip(montage, { sourceId: source.id, track: 'video', layer: 3 }), null);
  assert.equal(addClip(montage, { sourceId: 'source-missing', track: 'video' }), null);
  assert.equal(montage.clips.length, 1);
});

test('un clip peut faire exactement la longueur minimale, et l’atteint toujours', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 1 });
  const last = addClip(montage, { sourceId: source.id, track: 'video', inSec: 0.95 });
  assert.ok(last);
  assert.equal(last.out, 1);
  // A too-short range is widened to the minimum, not refused: to the first
  // millisecond that really gives 50 ms (0.25 - 0.2 is 0.04999... in floats,
  // which the server would refuse).
  const short = addClip(montage, { sourceId: source.id, track: 'audio', inSec: 0.2, outSec: 0.21 });
  assert.deepEqual([short.in, short.out], [0.2, 0.251]);
  const exact = addClip(montage, { sourceId: source.id, track: 'audio', inSec: 0.5, outSec: 0.51 });
  assert.deepEqual([exact.in, exact.out], [0.5, 0.55]);
  // From zero, 0.05 is exactly 50 ms: no extra millisecond.
  const first = addClip(montage, { sourceId: source.id, track: 'audio', inSec: 0, outSec: 0.01 });
  assert.deepEqual([first.in, first.out], [0, 0.05]);
});

test('la première place libre ne regarde que le calque visé', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addTrack(montage, 'video');
  addClip(montage, { sourceId: source.id, track: 'video', layer: 1 });
  const bottom = addClip(montage, { sourceId: source.id, track: 'video', layer: 0 });
  assert.equal(bottom.start, 0);
});

test('chaque clip, posé ou coupé, a son propre identifiant', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const first = addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  const right = splitClip(montage, first.id, 2);
  const second = addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  const other = splitClip(montage, second.id, 6);
  const ids = [first, right, second, other].map((clip) => clip.id);
  assert.equal(new Set(ids).size, 4);
  assert.ok(ids.every((id) => id.startsWith('clip-')));
});

test('une recette de clip qui n’est pas un objet est ignorée', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const clip = addClip(montage, { sourceId: source.id, track: 'video', edit: 'crop' });
  assert.equal(clip.edit, null);
  assert.equal(setClipEdit(montage, clip.id, 'crop'), true);
  assert.equal(clip.edit, null);
  assert.equal(setClipEdit(montage, 'clip-missing', { speed: 2 }), false);
});

test('un clip ne se déplace ni avant zéro, ni vers une piste absente ; après une heure, si', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 2, outSec: 4 });
  assert.equal(moveClip(montage, clip.id, -1), false);
  assert.equal(moveClip(montage, clip.id, Number.NaN), false);
  assert.equal(moveClip(montage, clip.id, 0, 1), false);
  assert.equal(moveClip(montage, 'clip-missing', 0), false);
  assert.equal(clip.start, 2);
  assert.equal(moveClip(montage, clip.id, MAX_PROJECT_SEC - 4), true);
  assert.equal(montageTooLong(montage), false);
  // Past the hour the montage is only flagged: its export is blocked.
  assert.equal(moveClip(montage, clip.id, MAX_PROJECT_SEC - 1), true);
  assert.equal(montageTooLong(montage), true);

  addTrack(montage, 'video');
  assert.equal(moveClip(montage, clip.id, 1, 1), true);
  assert.equal(clip.layer, 1);
  assert.equal(clip.start, 1);
  // Without a layer the clip stays on its own.
  assert.equal(moveClip(montage, clip.id, 3), true);
  assert.equal(clip.layer, 1);
});

test('deux clips se touchent à une milliseconde près sans se chevaucher', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addClip(montage, { sourceId: source.id, track: 'video', start: 4, outSec: 4 });
  // Ends exactly where the other starts, then one millisecond inside it.
  const before = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  assert.ok(before);
  removeClip(montage, before.id);
  assert.ok(addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4.001 }));
  // Starts one millisecond before the end of the clip at 4–8.
  assert.ok(addClip(montage, { sourceId: source.id, track: 'video', start: 8 - 0.001, outSec: 1 }));
});

test('l’échange refuse un clip avec lui-même, un clip absent ou une autre famille de piste', () => {
  const montage = createMontage();
  const video = videoSource(montage, { duration: 10 });
  const first = addClip(montage, { sourceId: video.id, track: 'video', outSec: 4 });
  const second = addClip(montage, { sourceId: video.id, track: 'video', outSec: 2 });
  const sound = addClip(montage, { sourceId: video.id, track: 'audio', outSec: 4 });
  const before = JSON.stringify(montage.clips);
  assert.equal(swapClips(montage, first.id, first.id), false);
  assert.equal(swapClips(montage, first.id, 'clip-missing'), false);
  assert.equal(swapClips(montage, 'clip-missing', first.id), false);
  assert.equal(swapClips(montage, first.id, sound.id), false);
  assert.equal(JSON.stringify(montage.clips), before);
  assert.equal(montage.selectedClipId, sound.id);
  assert.ok(second);
});

// V1: A (0–4) then C; V2: B (0–5). Swapping A and B puts B on V1, where C is
// pushed only when B now covers it.
function swapScene(cStart) {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addTrack(montage, 'video');
  const a = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  const c = addClip(montage, { sourceId: source.id, track: 'video', start: cStart, outSec: 2 });
  const b = addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 0, outSec: 5 });
  assert.ok(a && b && c);
  return { montage, a, b, c };
}

test('un échange entre calques pousse ce qu’il recouvre, et rien d’autre', () => {
  const cases = [
    [4, 5],
    [6, 6],
    [5 - 0.001, 5 - 0.001],
  ];
  for (const [cStart, expected] of cases) {
    for (const order of ['a-b', 'b-a']) {
      const { montage, a, b, c } = swapScene(cStart);
      const swapped = order === 'a-b' ? swapClips(montage, a.id, b.id) : swapClips(montage, b.id, a.id);
      assert.equal(swapped, true);
      assert.deepEqual([b.layer, b.start, a.layer, a.start], [0, 0, 1, 0], `${cStart} ${order}`);
      assert.equal(c.start, expected, `${cStart} ${order}`);
    }
  }
});

test('un échange qui pousse le projet au-delà d’une heure est fait, et le montage signalé', () => {
  for (const [length, tooLong] of [
    [MAX_PROJECT_SEC - 2, false],
    [MAX_PROJECT_SEC - 1, true],
  ]) {
    const montage = createMontage();
    const source = videoSource(montage, { duration: MAX_PROJECT_SEC });
    addTrack(montage, 'video');
    const a = addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 1 });
    const c = addClip(montage, { sourceId: source.id, track: 'video', start: 1, outSec: length });
    const b = addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 0, outSec: 2 });
    assert.equal(swapClips(montage, a.id, b.id), true);
    assert.equal(clipEnd(c), length + 2, 'le clip suivant est poussé');
    assert.equal(montageTooLong(montage), tooLong);
    assert.equal(montage.selectedClipId, b.id);
  }
});

test('rogner suit la vitesse du clip et reste dans la source', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 5, inSec: 1, outSec: 9 });
  clip.speed = 2;
  // One timeline second is two source seconds at speed 2.
  assert.equal(trimClip(montage, clip.id, 'end', 1), true);
  assert.equal(clip.out, 11);
  assert.equal(trimClip(montage, clip.id, 'start', 1), true);
  assert.deepEqual([clip.start, clip.in], [6, 3]);
  // The left edge cannot go before the start of the source, even with room
  // on the timeline; the right edge can reach its end, not pass it.
  assert.equal(trimClip(montage, clip.id, 'start', -2), false);
  assert.equal(trimClip(montage, clip.id, 'end', 4.5), true);
  assert.equal(clip.out, 20);
  assert.equal(trimClip(montage, clip.id, 'end', 0.5), false);
  assert.equal(trimClip(montage, clip.id, 'end', Number.NaN), false);
  assert.equal(trimClip(montage, 'clip-missing', 'end', -1), false);
  assert.deepEqual([clip.start, clip.in, clip.out], [6, 3, 20]);
});

test('rogner jusqu’à la longueur minimale exacte est permis', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 1 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', outSec: 0.1 });
  assert.equal(trimClip(montage, clip.id, 'end', -0.05), true);
  assert.equal(clipDuration(clip), 0.05);
});

test('supprimer ne touche la sélection que si elle visait ce clip', () => {
  const montage = createMontage();
  const source = videoSource(montage);
  const first = addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  const second = addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  assert.equal(removeClip(montage, 'clip-missing'), false);
  assert.equal(montage.clips.length, 2);
  assert.equal(removeClip(montage, first.id), true);
  assert.equal(montage.selectedClipId, second.id);
  assert.equal(removeClip(montage, second.id), true);
  assert.equal(montage.selectedClipId, null);
});

test('une coupe suit la vitesse et peut laisser deux clips de longueur minimale', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20 });
  const fast = addClip(montage, { sourceId: source.id, track: 'video', start: 0, inSec: 2, outSec: 10 });
  fast.speed = 2;
  const right = splitClip(montage, fast.id, 1);
  assert.deepEqual([fast.out, right.in, right.start], [4, 4, 1]);
  assert.equal(splitClip(montage, right.id, clipEnd(right) - 0.01), null);

  const tiny = addClip(montage, { sourceId: source.id, track: 'audio', start: 0, outSec: 0.1 });
  const half = splitClip(montage, tiny.id, 0.05);
  assert.ok(half);
  assert.equal(clipDuration(tiny), 0.05);
});

test('la coupe au playhead ignore les clips qui ne le traversent pas', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 4 });
  addClip(montage, { sourceId: source.id, track: 'video', start: 4, outSec: 4 });
  addClip(montage, { sourceId: source.id, track: 'audio', start: 3, outSec: 4 });
  assert.equal(splitAt(montage, 4).length, 1);
  assert.equal(splitAt(montage, 20).length, 0);
  assert.equal(montage.clips.length, 4);
});

test('les clips actifs vont du calque le plus bas au plus haut, bords compris à 1 ms', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addTrack(montage, 'video');
  const high = addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 2, outSec: 4 });
  const low = addClip(montage, { sourceId: source.id, track: 'video', start: 2, outSec: 4 });
  assert.deepEqual(activeClips(montage, 3).map((clip) => clip.id), [low.id, high.id]);
  assert.equal(activeClips(montage, 2 - 0.001).length, 2);
  assert.equal(activeClips(montage, 6 - 0.001).length, 0);
  assert.equal(activeClips(montage, 7).length, 0);
});

test('un clip décalé d’une milliseconde garde encore sa source entière', () => {
  for (const field of ['start', 'in']) {
    const montage = createMontage();
    const source = videoSource(montage, { duration: 20 });
    const clip = addClip(montage, { sourceId: source.id, track: 'video', outSec: 20 });
    clip[field] = 0.001;
    assert.equal(isWholeSourceClip(montage, clip), true, field);
  }
});

test('la recette refuse un clip trop court ou sans source, et accepte la longueur minimale', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 1 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', outSec: 0.05 });
  assert.ok(buildComposePayload(montage));
  clip.out = 0.04;
  assert.equal(buildComposePayload(montage), null);
  clip.out = 0.05;
  montage.sources.length = 0;
  assert.equal(buildComposePayload(montage), null);
});

test('la recette refuse un montage vide, et un clip trop court même à côté d’un clip valable', () => {
  assert.equal(buildComposePayload(createMontage()), null);
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  const short = addClip(montage, { sourceId: source.id, track: 'audio', outSec: 1 });
  assert.ok(buildComposePayload(montage));
  short.out = 0.04;
  assert.equal(buildComposePayload(montage), null);
});

test('la recette envoie une source partagée une seule fois, et un titre nettoyé', () => {
  const montage = createMontage();
  const source = videoSource(montage, { id: 'shared', duration: 10 });
  addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  addClip(montage, { sourceId: source.id, track: 'audio', outSec: 4 });
  const payload = buildComposePayload(montage, { title: '  Best of  ' });
  assert.deepEqual(payload.sources, ['shared']);
  assert.deepEqual(payload.recipe.clips.map((clip) => clip.source), [0, 0]);
  assert.equal(payload.title, 'Best of');
  assert.equal(buildComposePayload(montage).title, '');
});

test('la recette range les clips par début, puis vidéo avant son, puis calque', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addTrack(montage, 'video');
  addClip(montage, { sourceId: source.id, track: 'video', start: 5, outSec: 2 });
  addClip(montage, { sourceId: source.id, track: 'audio', start: 0, outSec: 2 });
  addClip(montage, { sourceId: source.id, track: 'video', layer: 1, start: 0, outSec: 2 });
  addClip(montage, { sourceId: source.id, track: 'video', start: 0, outSec: 2 });
  const order = buildComposePayload(montage).recipe.clips.map(
    (clip) => `${clip.track}:${clip.layer}@${clip.startSec}`,
  );
  assert.deepEqual(order, ['video:0@0', 'video:1@0', 'audio:0@0', 'video:0@5']);
});

test('une coupe à un instant non fini est refusée sans rien changer', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 10 });
  addClip(montage, { sourceId: source.id, track: 'video', outSec: 4 });
  const before = JSON.stringify(montage);
  for (const at of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
    assert.equal(splitClip(montage, montage.clips[0].id, at), null);
    assert.deepEqual(splitAt(montage, at), []);
  }
  assert.equal(JSON.stringify(montage), before);
});

// The server checks `outSec - inSec >= 0.05` on the numbers it receives. The
// recipe used to round them to the millisecond after the model had checked the
// raw values, so a clip of minimal length could reach it as 0.04999 s. It now
// carries the model's own numbers.
test('un clip de longueur minimale reste valide pour le serveur une fois dans la recette', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', inSec: 0.1, outSec: 0.12 });
  if (clip) {
    const [sent] = buildComposePayload(montage).recipe.clips;
    assert.ok(sent.outSec - sent.inSec >= 0.05, `${sent.outSec} - ${sent.inSec}`);
  }
});

// The timeline turns pixels into seconds (1.3095238095238095 s). The model
// keeps every time on the millisecond, so the recipe and the clock stay
// readable, and derived times (a trim, a cut, a push) do not drift into
// 2.4699999999999998.
test('positions, entrées et sorties restent sur la milliseconde', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 20.12345 });
  assert.equal(source.durationSec, 20.123);
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 1.23456, inSec: 0.33333 });
  assert.deepEqual([clip.start, clip.in, clip.out], [1.235, 0.333, 20.123]);
  assert.equal(moveClip(montage, clip.id, 1.3095238095238095), true);
  assert.equal(clip.start, 1.31);
  assert.equal(trimClip(montage, clip.id, 'start', 2.47 - 1.31), true);
  assert.deepEqual([clip.start, clip.in], [2.47, 1.493]);
  assert.equal(trimClip(montage, clip.id, 'end', -0.12345), true);
  assert.equal(clip.out, 20);
  const right = splitClip(montage, clip.id, 5.55555);
  assert.deepEqual([right.start, right.in, clip.out], [5.556, 4.579, 4.579]);
  const after = addClip(montage, { sourceId: source.id, track: 'video' });
  assert.equal(after.start, 20.977);
  const grid = (value) => Math.round(value * 1000) / 1000 === value;
  for (const each of montage.clips) {
    assert.ok([each.start, each.in, each.out].every(grid), JSON.stringify(each));
  }
});

// --- Edge cases of the per-clip edit (mutation round) ----------------------

function editedClip(segments, { duration = 6, inSec = 0, outSec = duration, speed = 1 } = {}) {
  const montage = createMontage();
  const source = videoSource(montage, { duration });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0, inSec, outSec });
  clip.edit = { speed, segments };
  return { montage, source, clip };
}

test('une édition sans segment garde toute la source', () => {
  const { clip } = editedClip([]);
  assert.equal(clipDuration(clip), 6);
});

test('les segments inutilisables d’une édition sont ignorés', () => {
  // Only [1, 2] and [3, 4] are usable: a string, a single bound, a NaN, an
  // infinite end and an empty or reversed range keep nothing.
  const { clip } = editedClip([[1, 2], '57', [5], [Number.NaN, 6], [4.5, Number.POSITIVE_INFINITY], [5, 5], [5.5, 5.2], [Number.NEGATIVE_INFINITY, 0.5], [3, 4]]);
  assert.equal(clipDuration(clip), 2);
});

test('des segments dans le désordre se lisent dans l’ordre de la source', () => {
  const { clip } = editedClip([[4, 5], [0, 1], [2, 3]]);
  assert.equal(clipDuration(clip), 3);
  assert.equal(clipSourceTime(clip, 0.5), 0.5);
  assert.equal(clipSourceTime(clip, 1.5), 2.5);
  assert.equal(clipSourceTime(clip, 2.5), 4.5);
  assert.equal(clipProjectTime(clip, 4.5), 2.5);
});

test('une vitesse de clip inutilisable est neutre', () => {
  const { clip } = editedClip(null);
  for (const speed of [0, -2, Number.NaN, undefined]) {
    clip.speed = speed;
    assert.equal(clipDuration(clip), 6);
  }
});

test('un temps source avant le point d’entrée tombe au début du clip', () => {
  const { clip } = editedClip(null, { inSec: 2, outSec: 5 });
  clip.start = 1;
  assert.equal(clipProjectTime(clip, 1), 1);
  assert.equal(clipProjectTime(clip, Number.NEGATIVE_INFINITY), 1);
});

test('une édition sur un clip inconnu est refusée sans erreur', () => {
  const { montage } = editedClip(null);
  assert.equal(setClipEdit(montage, 'clip-missing', { speed: 2 }), false);
});

test('une édition qui rend exactement la durée minimale est acceptée', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 6 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0, inSec: 0, outSec: 0.1 });
  // 0.1 / 2 is exactly the 0.05 s minimum.
  assert.equal(setClipEdit(montage, clip.id, { speed: 2 }), true);
  assert.equal(clip.edit.speed, 2);
  assert.equal(setClipEdit(montage, clip.id, { speed: 4 }), false);
  assert.equal(clip.edit.speed, 2);
});

test('la poignée de fin ne dépasse pas la fin du fichier source', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 6 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0, inSec: 0, outSec: 5 });
  assert.equal(trimClip(montage, clip.id, 'end', 2), false);
  assert.equal(clip.out, 5);
  assert.equal(trimClip(montage, clip.id, 'end', 1), true);
  assert.equal(clip.out, 6);
});

test('une poignée qui rendrait le clip trop court ne change rien', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 6 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', start: 0, inSec: 0, outSec: 4 });
  assert.equal(trimClip(montage, clip.id, 'end', -3.99), false);
  assert.equal(clip.out, 4);
});

test('une poignée lâchée sans bouger sur une coupe ne déplace pas le bord', () => {
  // The out point rests on the end of a kept range, the in point on the start
  // of one: a drag of 0 leaves both where they are.
  const { montage, clip } = editedClip([[0, 2], [4, 6]], { inSec: 4, outSec: 6 });
  assert.equal(trimClip(montage, clip.id, 'start', 0), true);
  assert.equal(clip.in, 4);
  const other = editedClip([[0, 2], [4, 6]], { inSec: 0, outSec: 2 });
  assert.equal(trimClip(other.montage, other.clip.id, 'end', 0), true);
  assert.equal(other.clip.out, 2);
});

test('la poignée de début qui arrive pile sur une coupe s’arrête au premier instant gardé', () => {
  const { montage, clip } = editedClip([[0, 2], [4, 6]], { inSec: 5, outSec: 6 });
  clip.start = 1;
  assert.equal(trimClip(montage, clip.id, 'start', -1), true);
  assert.equal(clip.in, 4);
  assert.equal(clip.start, 0);
});

test('un clip dont la source a disparu ne se rogne pas', () => {
  const { montage, clip } = editedClip(null);
  montage.sources = [];
  assert.equal(trimClip(montage, clip.id, 'end', -1), false);
  assert.equal(clip.out, 6);
});

test('la poignée de début recule sans compter les segments gardés après elle', () => {
  const { montage, clip } = editedClip([[0, 2], [4, 6]], { inSec: 1, outSec: 2 });
  clip.start = 1;
  assert.equal(trimClip(montage, clip.id, 'start', -0.5), true);
  assert.equal(clip.in, 0.5);
  assert.equal(clip.start, 0.5);
});

// --- Preferred preview clip, file kinds and export bounds ------------------

test('la preview préférée montre le clip choisi même sous un calque supérieur', () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: videoSource(montage, { duration: 10 }).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: videoSource(montage, { id: 'video-2', duration: 4 }).id, track: 'video', layer: 1, start: 2 });
  assert.equal(previewClip(montage, 'video', 3).id, high.id);
  assert.equal(previewClip(montage, 'video', 3, low.id).id, low.id);
  // Outside its own interval the preference falls back to the usual rule.
  assert.equal(previewClip(montage, 'video', 7, high.id).id, low.id);
  assert.equal(previewClip(montage, 'video', 1, 'clip-missing').id, low.id);
  // A preference that does not apply keeps the topmost of the stacked clips.
  assert.equal(previewClip(montage, 'video', 3, 'clip-missing').id, high.id);
  assert.equal(previewClip(montage, 'video', 3, null).id, high.id);
  assert.equal(previewClip(montage, 'video', 1, null).id, low.id);
});

test('la preview préférée refuse un clip masqué, une piste masquée ou un autre type', () => {
  const montage = createMontage();
  addTrack(montage, 'video');
  const low = addClip(montage, { sourceId: videoSource(montage, { duration: 10 }).id, track: 'video', layer: 0, start: 0 });
  const high = addClip(montage, { sourceId: videoSource(montage, { id: 'video-2', duration: 4 }).id, track: 'video', layer: 1, start: 2 });
  low.hidden = true;
  assert.equal(previewClip(montage, 'video', 1, low.id), null);
  assert.equal(previewClip(montage, 'video', 3, low.id).id, high.id);
  low.hidden = false;
  findTrack(montage, 'video', 0).hidden = true;
  assert.equal(previewClip(montage, 'video', 1, low.id), null);
  findTrack(montage, 'video', 0).hidden = false;
  // A clip of the other family is never preferred for this editor.
  const song = addClip(montage, { sourceId: audioSource(montage).id, track: 'audio', start: 0, outSec: 4 });
  assert.equal(previewClip(montage, 'video', 1, song.id).id, low.id);
  assert.equal(previewClip(montage, 'audio', 1, low.id).id, song.id);
});

test('un fichier de montage se reconnaît à son extension, sans regarder son type MIME', () => {
  for (const name of ['a.mp4', 'b.mov', 'c.m4v', 'd.mkv', 'e.webm', 'f.avi', 'A.MP4', 'clip.MoV']) {
    assert.equal(montageFileKind(name), 'video', name);
  }
  for (const name of ['a.mp3', 'b.wav', 'c.ogg', 'd.m4a', 'e.aac', 'f.flac', 'g.opus', 'SON.MP3']) {
    assert.equal(montageFileKind(name), 'audio', name);
  }
  assert.equal(montageFileKind('a.b.mp4'), 'video');
  assert.equal(montageFileKind('a.b.mp3'), 'audio');
  for (const name of ['no-extension', 'a.ts', 'b.3gp', 'c.flv', 'd.wma', 'e.mp4.txt', 'f.', '', null, undefined]) {
    assert.equal(montageFileKind(name), null, String(name));
  }
});

test('un montage plus court que le minimum du serveur n’a pas de recette', () => {
  const montage = createMontage();
  const source = videoSource(montage, { duration: 1 });
  const clip = addClip(montage, { sourceId: source.id, track: 'video', inSec: 0, outSec: 0.1 });
  assert.ok(clip);
  // The clip's own speed shortens the timeline: 0.1 s at speed 4 is 0.025 s,
  // below the server's 0.05 s minimum ("Le montage est vide").
  clip.speed = 4;
  assert.equal(projectDuration(montage), 0.025);
  assert.ok(projectDuration(montage) < MIN_PROJECT_SEC);
  assert.equal(buildComposePayload(montage), null);
  // At normal speed the same clip lasts 0.1 s, which the server takes.
  clip.speed = 1;
  assert.equal(projectDuration(montage), 0.1);
  assert.ok(buildComposePayload(montage));
});
