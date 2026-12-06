// Audio/video editor — the tools work on the clip on stage, not the whole
// source.
//
// What this file protects:
//  - the range of a clip (`in` → `out`) and the durations the editor reports
//    for it: the kept part of the source and the length the clip lasts on the
//    timeline (edit rendered, then the clip's own speed);
//  - the trim fields and the cut selection bounded by that range, and the I
//    and O keys that mark it at the playhead;
//  - how av.js applies them: the trim fields follow the clip on stage and its
//    trims, the media summary shows the clip's durations, a
//    save the timeline refuses is rolled back and notified, the history
//    fallback, an other-kind pick that keeps the stage, the display-scale
//    preview only when the caller allows it, and `keepSources` ownership.
//
// The arithmetic is tested through its pure functions (clip-range.js). av.js is
// driven for real: a fake DOM and media element live in
// helpers/fake-editor-dom.mjs, the editor is built with a real montage timeline
// over a prebuilt montage, and the test observes the fields, the panel and the
// toasts it produces. The two clip-session rules that cannot be counted from
// the rendered page (a save skipped or refused, the single other-kind notice)
// are called directly on the module av.js uses.

import assert from 'node:assert/strict';
import { after, test } from 'node:test';

import {
  clampSelectionToRange,
  clipKeptDuration,
  clipRange,
  clipRangePlaceholders,
  clipResultDuration,
  selectionRange,
} from '../../web/app/views/editor/clip-range.js';
import { notifyOtherKindClip, saveClipEdit } from '../../web/app/views/editor/clip-session.js';
import {
  addClip,
  addSource,
  createMontage,
  setClipEdit,
  splitClip,
} from '../../web/app/views/editor/montage-model.js';
import { formatClock } from '../../web/app/core/editor-helpers.js';
import { state } from '../../web/app/core/state.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');
const { createAvEditor } = await import('../../web/app/views/editor/av.js');

after(() => dom.restore());

// The bug's montage: a 6.0 s video, whole, split at 3.4 s. The right piece is
// selected: in 3.4, out 6.0, 2.6 s on the timeline.
function splitSixSecondVideo() {
  const montage = createMontage();
  const source = addSource(montage, {
    itemId: 'video-1',
    title: 'Vidéo',
    kind: 'video',
    durationSec: 6,
    mediaUrl: 'https://overlay.test/video-1.mp4',
  });
  const left = addClip(montage, { sourceId: source.id, track: 'video' });
  const right = splitClip(montage, left.id, 3.4);
  assert.ok(left, 'the source must become a clip');
  assert.ok(right, 'the split at 3.4 s must create the right piece');
  return { montage, left, right };
}

// --- range and durations -------------------------------------------------

test('la plage d’un clip découpé est sa portion de source', () => {
  const { left, right } = splitSixSecondVideo();
  assert.deepEqual(clipRange(left), { start: 0, end: 3.4 });
  assert.deepEqual(clipRange(right), { start: 3.4, end: 6 });
  // Degenerate bounds describe no range; without a clip there is none either.
  assert.equal(clipRange(null), null);
  assert.equal(clipRange({ in: 2, out: 2 }), null);
  assert.equal(clipRange({ in: 0, out: Number.NaN }), null);
  assert.deepEqual(clipRange({ in: -0.5, out: 2 }), { start: 0, end: 2 });
});

test('les champs de découpe annoncent la plage du clip', () => {
  const { right } = splitSixSecondVideo();
  assert.deepEqual(clipRangePlaceholders(right, 6), { start: '0:03,4', end: '0:06,0' });
  // The end is not frozen at the first source duration: another clip moves it.
  assert.deepEqual(clipRangePlaceholders({ in: 3.4, out: 4.8 }, 6), { start: '0:03,4', end: '0:04,8' });
  // Without a clip, the whole source keeps the fields it had before.
  assert.deepEqual(clipRangePlaceholders(null, 6), { start: '0:00,0', end: '0:06,0' });
});

test('la sélection est bornée à la plage du clip', () => {
  const { right } = splitSixSecondVideo();
  const range = selectionRange(right, 6);
  assert.deepEqual(range, { start: 3.4, end: 6 });
  assert.deepEqual(clampSelectionToRange([1, 5], range), [3.4, 5]);
  assert.deepEqual(clampSelectionToRange([4, 9], range), [4, 6]);
  assert.deepEqual(clampSelectionToRange([5, 1], range), [3.4, 5]);
  // A selection wholly outside the clip keeps nothing.
  assert.equal(clampSelectionToRange([1, 2], range), null);
  assert.equal(clampSelectionToRange(null, range), null);
  // A selection that only touches an edge has no length: [3.4, 3.4] and
  // [6, 6] are empty, not a valid selection.
  assert.equal(clampSelectionToRange([1, 3.4], range), null);
  assert.equal(clampSelectionToRange([6, 8], range), null);
  // A missing or non-numeric bound becomes NaN and keeps nothing.
  assert.equal(clampSelectionToRange([], range), null);
  assert.equal(clampSelectionToRange([1], range), null);
  assert.equal(clampSelectionToRange([undefined, 5], range), null);
  assert.equal(clampSelectionToRange([1, 'x'], range), null);
  // Without a clip, the whole source stays available, as before the montage.
  assert.deepEqual(clampSelectionToRange([1, 5], selectionRange(null, 6)), [1, 5]);
  assert.deepEqual(clampSelectionToRange([-1, 7], selectionRange(null, 6)), [0, 6]);
});

test('les durées affichées sont celles du clip, pas celles du fichier', () => {
  const { montage, right } = splitSixSecondVideo();
  // The right piece keeps 3.4 → 6.0 of the source: 2.6 s, not the 6 s file.
  assert.equal(clipKeptDuration(right), 2.6);
  assert.equal(clipResultDuration(right), 2.6);
  // No edit, speed 1: both lengths read the same, so the summary shows one.
  assert.equal(formatClock(clipKeptDuration(right)), '0:02,6');
  assert.equal(formatClock(clipResultDuration(right)), '0:02,6');

  // An edit at ×2 renders the kept 2.6 s as 1.3 s; the kept range stays 2.6 s.
  assert.equal(setClipEdit(montage, right.id, { speed: 2 }), true);
  assert.equal(clipKeptDuration(right), 2.6);
  assert.equal(clipResultDuration(right), 1.3);

  // The clip's own montage speed comes after the edit: with no edit, a
  // clip.speed of 2 makes the 2.6 s range last 1.3 s on the timeline.
  const fast = splitSixSecondVideo().right;
  fast.speed = 2;
  assert.equal(clipKeptDuration(fast), 2.6);
  assert.equal(clipResultDuration(fast), 1.3);
  assert.equal(formatClock(clipKeptDuration(fast)), '0:02,6');
  assert.equal(formatClock(clipResultDuration(fast)), '0:01,3');

  // An edit at ×2 AND clip.speed 2: 2.6 / 2 / 2 = 0.65 s on the timeline.
  const twice = splitSixSecondVideo();
  assert.equal(setClipEdit(twice.montage, twice.right.id, { speed: 2 }), true);
  twice.right.speed = 2;
  assert.equal(clipKeptDuration(twice.right), 2.6);
  assert.equal(clipResultDuration(twice.right), 0.65);

  // An internal cut follows the edit: (4 - 3.4) + (6 - 5) = 1.6 s kept;
  // at edit ×2 and clip speed 1 that is 0.8 s on the timeline.
  const cut = splitSixSecondVideo();
  assert.equal(setClipEdit(cut.montage, cut.right.id, { segments: [[3.4, 4], [5, 6]], speed: 2 }), true);
  assert.equal(clipKeptDuration(cut.right), 2.6);
  assert.equal(clipResultDuration(cut.right), 0.8);
});

// --- av.js behaviour -----------------------------------------------------

const SOURCE_URL = 'https://overlay.test/audio-1.mp3';
const ARTWORK_URL = 'https://overlay.test/audio-1.png';
const SOUND_NOTICE =
  'Les outils modifient le clip affiché ; ce clip son se déplace, se coupe ou se supprime sur la frise.';
const PICTURE_NOTICE =
  'Les outils modifient le son affiché ; ce clip vidéo se déplace, se coupe ou se supprime sur la frise.';

function resetWorld() {
  dom.reset();
  state.activeGuildId = 'guild-1';
  state.uploads.length = 0;
}

async function flush() {
  for (let round = 0; round < 20; round += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

// Builds a real montage timeline over a prebuilt montage and drives the real
// createAvEditor on an audio media of a known duration. `videoClip` adds a
// clip of the other kind to the same montage; `artworkUrl` gives the sound a
// picture, so the display tool has something to size.
async function audioEditorWith({
  clips = [{ inSec: 0, outSec: 6 }],
  durationSec = 6,
  allowDisplayScale = false,
  artworkUrl = null,
  videoClip = null,
  otherAudio = null,
} = {}) {
  resetWorld();
  const montage = createMontage();
  const source = addSource(montage, {
    itemId: 'audio-1',
    title: 'Son',
    kind: 'audio',
    durationSec,
    mediaUrl: SOURCE_URL,
  });
  assert.ok(source, 'the audio source is added');
  const added = clips.map((spec) => {
    const clip = addClip(montage, {
      sourceId: source.id,
      track: 'audio',
      start: spec.start ?? null,
      inSec: spec.inSec,
      outSec: spec.outSec,
      edit: spec.edit ?? null,
    });
    assert.ok(clip, `clip ${JSON.stringify(spec)} is added`);
    return clip;
  });
  let video = null;
  if (videoClip) {
    const videoSource = addSource(montage, {
      itemId: 'video-1',
      title: 'Vidéo',
      kind: 'video',
      durationSec: videoClip.durationSec ?? 4,
      mediaUrl: 'https://overlay.test/video-1.mp4',
    });
    assert.ok(videoSource, 'the video source is added');
    const clip = addClip(montage, {
      sourceId: videoSource.id,
      track: 'video',
      start: videoClip.start ?? 0,
      inSec: videoClip.inSec ?? 0,
      outSec: videoClip.outSec ?? (videoClip.durationSec ?? 4),
    });
    assert.ok(clip, 'the video clip is added');
    video = { source: videoSource, clip };
  }
  let other = null;
  if (otherAudio) {
    // A second sound from another file, so moving to its clip loads a new
    // media; `hold` keeps that load in flight until the test settles it.
    const otherSource = addSource(montage, {
      itemId: 'audio-2',
      title: 'Autre son',
      kind: 'audio',
      durationSec: otherAudio.durationSec,
      mediaUrl: otherAudio.mediaUrl,
    });
    assert.ok(otherSource, 'the other audio source is added');
    const clip = addClip(montage, {
      sourceId: otherSource.id,
      track: 'audio',
      start: otherAudio.start,
      inSec: 0,
      outSec: otherAudio.durationSec,
    });
    assert.ok(clip, 'the other audio clip is added');
    dom.setMediaMetadata(otherAudio.mediaUrl, {
      durationSec: otherAudio.durationSec,
      videoWidth: 0,
      hold: otherAudio.hold,
      error: otherAudio.error,
    });
    other = { source: otherSource, clip };
  }
  dom.setMediaMetadata(SOURCE_URL, { durationSec, videoWidth: 0 });
  const frame = dom.createFrame();
  let timeline = null;
  const createTimeline = (options) => {
    // av.js passes the callbacks that drive its own view and its initial
    // source. This test supplies a prebuilt montage instead of that source, so
    // the real timeline is wired to the editor's onChange/onSelect.
    const { initialSource, ...rest } = options;
    timeline = createMontageTimeline({ ...rest, montage, initialSource: null });
    return timeline;
  };
  const editor = await createAvEditor({
    src: SOURCE_URL,
    blob: null,
    kind: 'audio',
    durationHint: durationSec,
    title: 'Son',
    frame,
    onChange: () => {},
    // Omitting the option is the case under test: the editor must not enable
    // the display scale by itself.
    ...(allowDisplayScale ? { allowDisplayScale: true } : {}),
    artworkUrl,
    createTimeline,
  });
  await flush();
  assert.ok(timeline, 'the editor builds its montage timeline');
  return { montage, source, clips: added, video, other, timeline, frame, editor };
}

function clipNode(timeline, clip) {
  const node = timeline.element.querySelector(`[data-clip-id="${clip.id}"]`);
  assert.ok(node, `clip ${clip.id} is rendered`);
  return node;
}

function railTool(frame, label) {
  return frame.rail.querySelectorAll('button').find((node) => node.textContent.includes(label)) || null;
}

function railButton(frame, label) {
  const button = railTool(frame, label);
  assert.ok(button, `the ${label} tool is on the rail`);
  return button;
}

function speedChip(frame, label) {
  const chip = frame.panel.querySelectorAll('.chip').find((node) => node.textContent.includes(label));
  assert.ok(chip, `the ${label} speed is in the panel`);
  return chip;
}

function field(frame, label) {
  const input = frame.panel.querySelector(`input[aria-label="${label}"]`);
  assert.ok(input, `the ${label} field is in the panel`);
  return input;
}

function panelButton(frame, label) {
  const button = frame.panel.querySelectorAll('button').find((node) => node.textContent.includes(label));
  assert.ok(button, `the ${label} button is in the panel`);
  return button;
}

function factValue(frame, label) {
  const facts = frame.panel.querySelector('.editor-facts');
  assert.ok(facts, 'the media summary is in the panel');
  for (const row of facts.querySelectorAll('div')) {
    const term = row.querySelector('dt');
    const value = row.querySelector('dd');
    if (term && value && term.textContent === label) {
      return value.textContent;
    }
  }
  return null;
}

// --- a. trim fields and bounded selection --------------------------------

test('les champs de découpe suivent le clip affiché puis ses rognages', async () => {
  const { timeline, frame, clips, editor } = await audioEditorWith({
    clips: [
      { start: 0, inSec: 2, outSec: 5 },
      { start: 3, inSec: 1, outSec: 4 },
    ],
  });
  const [first, second] = clips;
  assert.equal(field(frame, 'Début de la sélection').placeholder, '0:02,0');
  assert.equal(field(frame, 'Fin de la sélection').placeholder, '0:05,0');

  // Trimming the end by one second changes the clip without replacing it: the
  // model change must refresh the fields on its own.
  const snap = timeline.element.querySelector('input[aria-label="Aimantation"]');
  assert.ok(snap, 'the snap toggle is rendered');
  snap.checked = false;
  const handle = clipNode(timeline, first).querySelector('.montage-clip-handle.is-end');
  assert.ok(handle, 'the end handle is rendered');
  handle.dispatch('pointerdown', { button: 0, pointerType: 'mouse', buttons: 1, pointerId: 11, clientX: 100 });
  dom.window.dispatch('pointermove', { clientX: 58, clientY: 10, pointerId: 11, buttons: 1 });
  dom.window.dispatch('pointerup', { clientX: 58, clientY: 10, pointerId: 11 });
  await flush();
  assert.equal(first.out, 4);
  assert.equal(field(frame, 'Fin de la sélection').placeholder, '0:04,0');
  assert.equal(field(frame, 'Début de la sélection').placeholder, '0:02,0');

  // Showing another clip refreshes them to that clip's range.
  clipNode(timeline, second).click();
  await flush();
  assert.equal(field(frame, 'Début de la sélection').placeholder, '0:01,0');
  assert.equal(field(frame, 'Fin de la sélection').placeholder, '0:04,0');

  // The typed selection is clamped to the clip range, not the whole source.
  field(frame, 'Début de la sélection').value = '0:00,0';
  field(frame, 'Fin de la sélection').value = '0:06,0';
  field(frame, 'Début de la sélection').dispatch('change');
  await flush();
  assert.equal(field(frame, 'Début de la sélection').value, '0:01,0');
  assert.equal(field(frame, 'Fin de la sélection').value, '0:04,0');
  assert.equal(panelButton(frame, 'Garder la sélection').disabled, false);
  assert.equal(panelButton(frame, 'Supprimer la sélection').disabled, false);
  editor.destroy();
  timeline.destroy();
});

test('I et O placent la sélection à la tête de lecture', async () => {
  // The hint of the Découper tool names these keys (tools.js): I marks the
  // start of the selection where the media is, O its end.
  const { frame, editor, timeline } = await audioEditorWith({
    clips: [{ inSec: 0, outSec: 6 }],
  });
  const media = frame.stage.querySelector('audio');
  assert.ok(media, 'the sound plays from an audio element on stage');
  assert.equal(panelButton(frame, 'Garder la sélection').disabled, true);

  media.currentTime = 1.5;
  assert.equal(editor.onKey({ key: 'i' }, false), true);
  media.currentTime = 4;
  assert.equal(editor.onKey({ key: 'O' }, false), true, 'the keys ignore the case');
  await flush();
  assert.equal(field(frame, 'Début de la sélection').value, '0:01,5');
  assert.equal(field(frame, 'Fin de la sélection').value, '0:04,0');
  assert.equal(panelButton(frame, 'Garder la sélection').disabled, false);
  assert.equal(panelButton(frame, 'Supprimer la sélection').disabled, false);

  // In a text field the letters are typed, not taken as shortcuts.
  media.currentTime = 2;
  assert.equal(editor.onKey({ key: 'i' }, true), false);
  await flush();
  assert.equal(field(frame, 'Début de la sélection').value, '0:01,5');
  editor.destroy();
  timeline.destroy();
});

// --- b. media summary ---------------------------------------------------

test('le résumé du média suit la durée gardée du clip', async () => {
  const { frame, editor, timeline } = await audioEditorWith({
    clips: [{ inSec: 2, outSec: 5 }],
  });
  // The clip keeps 3 s of the file: the panel says 3 s.
  assert.equal(factValue(frame, 'Durée'), '0:03,0');

  // At edit ×2 the clip lasts 1.5 s on the timeline: the panel compares the
  // kept range with the result.
  railButton(frame, 'Vitesse').click();
  speedChip(frame, '2×').click();
  await flush();
  assert.equal(factValue(frame, 'Durée'), '0:03,0 → 0:01,5');
  editor.destroy();
  timeline.destroy();
});

// --- c. saveEditedClip ---------------------------------------------------

test('la sauvegarde du clip ne réécrit pas une recette identique et rend un refus', () => {
  let stores = 0;
  const timeline = {
    setClipEdit() {
      stores += 1;
      return true;
    },
  };
  const edit = { objects: [] };
  const clip = { id: 'clip-1', edit: { speed: 2 }, editorState: null };

  // The stored recipe already says speed 2: no call, the clip keeps its state.
  assert.equal(saveClipEdit({ timeline, clip, recipe: { speed: 2 }, edit }), true);
  assert.equal(stores, 0);
  assert.deepEqual(clip.edit, { speed: 2 });
  assert.deepEqual(clip.editorState, { edit });

  // A changed recipe the timeline refuses makes the save fail, clip untouched.
  timeline.setClipEdit = () => {
    stores += 1;
    return false;
  };
  assert.equal(saveClipEdit({ timeline, clip, recipe: { speed: 0.5 }, edit }), false);
  assert.equal(stores, 1);
  assert.deepEqual(clip.edit, { speed: 2 });

  // An untouched clip keeps `edit: null` and is not written; no clip needs no
  // save either.
  const untouched = { id: 'clip-2', edit: null };
  assert.equal(saveClipEdit({ timeline, clip: untouched, recipe: {}, edit }), true);
  assert.equal(untouched.editorState, null);
  assert.equal(stores, 1);
  assert.equal(saveClipEdit({ timeline, clip: null, recipe: { speed: 2 }, edit }), true);
  assert.equal(stores, 1);
});

test('une recette vide est quand même enregistrée quand le clip porte un dessin', () => {
  // A drawing has no recipe field of its own once flattened into `overlay`:
  // the recipe can be {}. The objects alone mark the clip as edited, so the
  // timeline is asked to store {} and the editor state is kept.
  let calls = 0;
  let stored = null;
  const timeline = {
    setClipEdit(clipId, recipe) {
      calls += 1;
      stored = { clipId, recipe };
      return true;
    },
  };
  const clip = { id: 'clip-drawn', edit: null };
  const edit = { objects: [{ type: 'stroke' }] };
  assert.equal(saveClipEdit({ timeline, clip, recipe: {}, edit }), true);
  assert.equal(calls, 1);
  assert.deepEqual(stored, { clipId: 'clip-drawn', recipe: {} });
  assert.deepEqual(clip.editorState, { edit });
});

// --- d. refused commit ---------------------------------------------------

test('un commit refusé annule le changement et prévient', async () => {
  const { timeline, frame, clips, editor } = await audioEditorWith({
    clips: [{ inSec: 2, outSec: 5 }],
  });
  const [clip] = clips;
  // Refuse the change being committed, accept the restored recipe: the commit
  // must undo itself, not fail on the way back.
  const store = timeline.setClipEdit.bind(timeline);
  timeline.setClipEdit = (clipId, recipe) => (recipe && recipe.speed === 0.5 ? false : store(clipId, recipe));

  railButton(frame, 'Vitesse').click();
  speedChip(frame, '0,5×').click();
  await flush();

  const refusal = dom.toasts().find(
    (toast) =>
      toast.message ===
        'Ce clip ne tient plus à sa place avec ce réglage : il chevaucherait le clip suivant ou dépasserait la durée du montage.' &&
      toast.error,
  );
  assert.ok(refusal, 'the refusal is notified as an error');
  // The edit was rolled back: no history, the original recipe and summary.
  assert.equal(editor.canUndo(), false);
  assert.deepEqual(editor.recipe(), {});
  assert.equal(factValue(frame, 'Durée'), '0:03,0');
  assert.equal(clip.edit, null);
  editor.destroy();
  timeline.destroy();
});

// --- e. refused history restore -----------------------------------------

test('un retour d’historique refusé revient à l’index précédent', async () => {
  const { timeline, frame, clips, editor } = await audioEditorWith({
    clips: [{ inSec: 0, outSec: 6 }],
  });
  const [clip] = clips;
  railButton(frame, 'Vitesse').click();
  speedChip(frame, '2×').click();
  await flush();
  assert.equal(editor.canUndo(), true);
  assert.deepEqual(clip.edit, { speed: 2 });
  assert.equal(factValue(frame, 'Durée'), '0:06,0 → 0:03,0');

  // From now on the timeline refuses every restored recipe: undo cannot win.
  timeline.setClipEdit = () => false;
  editor.undo();
  await flush();

  const refusal = dom.toasts().find(
    (toast) =>
      toast.message ===
        'Ce clip ne tient plus à sa place avec ce réglage : il chevaucherait le clip suivant ou dépasserait la durée du montage.' &&
      toast.error,
  );
  assert.ok(refusal, 'the refusal is notified as an error');
  // The index and the edit are back on the accepted entry.
  assert.equal(editor.canUndo(), true);
  assert.equal(editor.canRedo(), false);
  assert.equal(editor.recipe().speed, 2);
  assert.deepEqual(clip.edit, { speed: 2 });
  assert.equal(factValue(frame, 'Durée'), '0:06,0 → 0:03,0');
  editor.destroy();
  timeline.destroy();
});

// --- f. clip of the other kind ------------------------------------------

test('choisir un clip de l’autre type prévient une seule fois par choix', () => {
  const messages = [];
  const notify = (message) => messages.push(message);

  // A video editor picking a sound clip twice: one notice per pick.
  assert.equal(notifyOtherKindClip({ clip: { track: 'audio' }, kind: 'video', notify }), true);
  assert.equal(notifyOtherKindClip({ clip: { track: 'audio' }, kind: 'video', notify }), true);
  assert.deepEqual(messages, [SOUND_NOTICE, SOUND_NOTICE]);

  // The sound editor says the other notice for a video clip.
  messages.length = 0;
  assert.equal(notifyOtherKindClip({ clip: { track: 'video' }, kind: 'audio', notify }), true);
  assert.deepEqual(messages, [PICTURE_NOTICE]);

  // The clip of the editor's own kind, and no clip, stay silent.
  messages.length = 0;
  assert.equal(notifyOtherKindClip({ clip: { track: 'audio' }, kind: 'audio', notify }), false);
  assert.equal(notifyOtherKindClip({ clip: null, kind: 'audio', notify }), false);
  assert.deepEqual(messages, []);
});

test('choisir un clip de l’autre type ne change pas le clip sur scène', async () => {
  const { timeline, frame, clips, video, editor } = await audioEditorWith({
    // The sound on stage has its own range and a ×2 edit; the video clip has a
    // different range. If the pick put the video on stage, every value read
    // below would move.
    clips: [{ start: 0, inSec: 2, outSec: 5, edit: { speed: 2 } }],
    videoClip: { durationSec: 4, start: 0, inSec: 0.5, outSec: 2.5 },
  });
  const [sound] = clips;
  assert.equal(field(frame, 'Début de la sélection').placeholder, '0:02,0');
  assert.equal(field(frame, 'Fin de la sélection').placeholder, '0:05,0');
  assert.equal(factValue(frame, 'Durée'), '0:03,0 → 0:01,5');
  assert.equal(editor.recipe().speed, 2);

  // Picking the video clip selects it on the timeline and shows the notice,
  // but the stage keeps the sound: the trim fields, the media summary and the
  // recipe still describe `sound`, not the picked clip.
  clipNode(timeline, video.clip).click();
  await flush();
  assert.equal(timeline.model.selectedClipId, video.clip.id);
  assert.equal(dom.toasts().filter((toast) => toast.message === PICTURE_NOTICE).length, 1);
  assert.equal(field(frame, 'Début de la sélection').placeholder, '0:02,0');
  assert.equal(field(frame, 'Fin de la sélection').placeholder, '0:05,0');
  assert.equal(factValue(frame, 'Durée'), '0:03,0 → 0:01,5');
  assert.equal(editor.recipe().speed, 2);
  assert.equal(editor.montageEdited(), true);
  assert.notEqual(timeline.model.selectedClipId, sound.id);
  editor.destroy();
  timeline.destroy();
});

// --- g. keepSources ownership -------------------------------------------

test('l’éditeur expose keepSources et transmet les item ids sans composer', async () => {
  const { timeline, editor } = await audioEditorWith();
  const sentIds = ['upload:sent-a', 'board-item-2'];
  let keptCalls = 0;
  let keptIds = null;
  let payloadOptions = null;
  timeline.keepSources = (itemIds) => {
    keptCalls += 1;
    keptIds = itemIds;
  };
  timeline.composePayload = (options) => {
    payloadOptions = options;
    return { payload: true };
  };

  assert.equal(typeof editor.keepSources, 'function');
  assert.equal(editor.keepSources(sentIds), undefined);
  assert.equal(keptCalls, 1);
  assert.equal(keptIds, sentIds, 'the sent item ids are forwarded as-is');
  assert.deepEqual(editor.montagePayload({ title: 'Titre' }), { payload: true });
  assert.equal(keptCalls, 1, 'composing the payload must not keep the uploads');
  assert.deepEqual(payloadOptions, { title: 'Titre' });
  editor.destroy();
  timeline.destroy();
});

// --- display scale opt-in ------------------------------------------------

test('l’échelle d’affichage n’existe que si l’éditeur l’autorise', async () => {
  // Without allowDisplayScale av.js builds no preview and adds no Affichage
  // tool, even for a sound with artwork.
  const withoutScale = await audioEditorWith({ artworkUrl: ARTWORK_URL });
  assert.equal(withoutScale.frame.stage.querySelector('.display-preview'), null);
  assert.equal(railTool(withoutScale.frame, 'Affichage'), null);
  withoutScale.editor.destroy();

  // With it, the overlay preview and the Affichage tool are there.
  const withScale = await audioEditorWith({ allowDisplayScale: true, artworkUrl: ARTWORK_URL });
  assert.ok(withScale.frame.stage.querySelector('.display-preview'));
  assert.ok(railTool(withScale.frame, 'Affichage'));
  withScale.editor.destroy();
});

// --- per-clip undo history ----------------------------------------------

test('l’historique d’un clip survit à un passage par un autre clip', async () => {
  const { timeline, frame, clips, editor } = await audioEditorWith({
    clips: [
      { start: 0, inSec: 0, outSec: 3 },
      { start: 3, inSec: 3, outSec: 6 },
    ],
  });
  const [first, second] = clips;
  // A has an undoable change; B keeps its own fresh history.
  railButton(frame, 'Vitesse').click();
  speedChip(frame, '2×').click();
  await flush();
  assert.equal(editor.canUndo(), true);

  clipNode(timeline, second).click();
  await flush();
  assert.equal(editor.canUndo(), false);

  // Back on A, its stack is still there and undo still reaches the old speed.
  clipNode(timeline, first).click();
  await flush();
  assert.equal(editor.canUndo(), true);
  editor.undo();
  await flush();
  assert.equal(editor.canUndo(), false);
  assert.deepEqual(editor.recipe(), {});
  assert.equal(factValue(frame, 'Durée'), '0:03,0');
  editor.destroy();
});

test('un redo d’un clip reste disponible après un passage par un autre clip', async () => {
  const { timeline, frame, clips, editor } = await audioEditorWith({
    clips: [
      { start: 0, inSec: 0, outSec: 3 },
      { start: 3, inSec: 3, outSec: 6 },
    ],
  });
  const [first, second] = clips;
  railButton(frame, 'Vitesse').click();
  speedChip(frame, '2×').click();
  await flush();
  editor.undo();
  await flush();
  assert.equal(editor.canRedo(), true);

  // The round trip must keep the redo branch, not only the current entry.
  clipNode(timeline, second).click();
  await flush();
  clipNode(timeline, first).click();
  await flush();
  assert.equal(editor.canUndo(), false);
  assert.equal(editor.canRedo(), true);

  editor.redo();
  await flush();
  assert.equal(editor.recipe().speed, 2);
  assert.equal(editor.canUndo(), true);
  assert.equal(editor.canRedo(), false);
  assert.equal(factValue(frame, 'Durée'), '0:03,0 → 0:01,5');
  editor.destroy();
});

test('un clip modifié ailleurs repart avec un historique neuf', async () => {
  const { timeline, frame, clips, editor } = await audioEditorWith({
    clips: [
      { start: 0, inSec: 0, outSec: 1 },
      { start: 3, inSec: 3, outSec: 6 },
    ],
  });
  const [first, second] = clips;
  railButton(frame, 'Vitesse').click();
  speedChip(frame, '2×').click();
  await flush();
  assert.equal(editor.canUndo(), true);

  clipNode(timeline, second).click();
  await flush();
  // Another writer replaced the clip's recipe while it was off stage: the
  // stored history and the cached editorState no longer describe the clip, so
  // showClip must start fresh on the new recipe.
  assert.equal(timeline.setClipEdit(first.id, { speed: 0.5 }), true);

  clipNode(timeline, first).click();
  await flush();
  assert.equal(editor.canUndo(), false);
  assert.equal(editor.recipe().speed, 0.5);
  assert.equal(factValue(frame, 'Durée'), '0:01,0 → 0:02,0');
  editor.destroy();
});

test('un changement fait pendant le chargement du clip suivant garde son historique', async () => {
  let release;
  const hold = new Promise((resolve) => {
    release = resolve;
  });
  const { timeline, frame, clips, other, editor } = await audioEditorWith({
    clips: [{ start: 0, inSec: 0, outSec: 3 }],
    otherAudio: { mediaUrl: 'https://overlay.test/audio-2.mp3', durationSec: 2, start: 3, hold },
  });
  const [first] = clips;
  railButton(frame, 'Vitesse').click();

  // The other clip's file is still loading: the stage, and the tools, still
  // belong to the first clip, so this change is one of its own.
  clipNode(timeline, other.clip).click();
  await flush();
  speedChip(frame, '2×').click();
  await flush();
  release();
  await flush();

  clipNode(timeline, first).click();
  await flush();
  assert.equal(editor.recipe().speed, 2);
  assert.equal(editor.canUndo(), true, 'the change made during the load is still undoable');
  editor.undo();
  await flush();
  assert.deepEqual(editor.recipe(), {});
  editor.destroy();
});

// A change on the first clip, then a stage that leaves it without showing
// another clip, then the first clip again: its change must still be undoable.
async function assertHistoryKeptAcross(leave, options) {
  const { timeline, frame, clips, other, editor } = await audioEditorWith(options);
  const [first] = clips;
  clipNode(timeline, first).click();
  await flush();
  railButton(frame, 'Vitesse').click();
  speedChip(frame, '2×').click();
  await flush();
  assert.equal(editor.canUndo(), true);

  await leave({ timeline, other });
  await flush();

  clipNode(timeline, first).click();
  await flush();
  assert.equal(editor.recipe().speed, 2);
  assert.equal(editor.canUndo(), true, 'the history survives the stage left empty');
  editor.destroy();
}

test('l’historique d’un clip survit à un passage sur un vide de la frise', async () => {
  await assertHistoryKeptAcross(
    ({ timeline }) => {
      // The clip starts at 2 s: scrubbing the ruler at 0 puts the playhead on
      // the empty start of the montage, so no clip is on stage.
      const ruler = timeline.element.querySelector('.montage-ruler');
      ruler.dispatch('pointerdown', { button: 0, pointerType: 'mouse', buttons: 1, pointerId: 3, clientX: 0 });
      dom.window.dispatch('pointerup', { clientX: 0, clientY: 0, pointerId: 3 });
    },
    { clips: [{ start: 2, inSec: 0, outSec: 3 }] },
  );
});

test('l’historique d’un clip survit à un passage sur un média illisible', async () => {
  await assertHistoryKeptAcross(
    async ({ timeline, other }) => {
      clipNode(timeline, other.clip).click();
    },
    {
      clips: [{ start: 0, inSec: 0, outSec: 3 }],
      otherAudio: { mediaUrl: 'https://overlay.test/broken.mp3', durationSec: 2, start: 3, error: true },
    },
  );
});
