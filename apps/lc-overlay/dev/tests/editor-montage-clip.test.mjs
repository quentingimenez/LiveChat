// Audio/video editor — the tools work on the clip on stage, not the whole
// source.
//
// What this file protects:
//  - the range of a clip (`in` → `out`) and the durations the editor reports
//    for it: the kept part of the source and the length the clip lasts on the
//    timeline (edit rendered, then the clip's own speed);
//  - the trim fields and the cut selection bounded by that range;
//  - the wiring in av.js: media summary, result line, a save the timeline
//    refuses, the history fallback, the other-kind notification and
//    `keepSources` ownership.
//
// av.js needs a <video>, a canvas and the whole editor: the arithmetic is
// tested through its pure functions (clip-range.js) and the wiring from the
// source text, like editor-wheel-zoom.test.mjs and editor-drag-pan.test.mjs.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  clampSelectionToRange,
  clipKeptDuration,
  clipRange,
  clipRangePlaceholders,
  clipResultDuration,
  selectionRange,
} from '../../web/app/views/editor/clip-range.js';
import {
  addClip,
  addSource,
  createMontage,
  setClipEdit,
  splitClip,
} from '../../web/app/views/editor/montage-model.js';
import { formatClock } from '../../web/app/core/editor-helpers.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');

const av = read('views/editor/av.js');

// Text of the `{ ... }` block starting at `open`, by brace depth. The blocks
// read below hold no brace inside a string or a comment.
function blockAt(source, open) {
  assert.ok(open >= 0, 'the block must start in the source');
  let depth = 0;
  for (let index = open; index < source.length; index += 1) {
    const char = source[index];
    if (char === '{') {
      depth += 1;
    } else if (char === '}') {
      depth -= 1;
      if (depth === 0) {
        return source.slice(open, index + 1);
      }
    }
  }
  return assert.fail('unbalanced block');
}

function blockAfter(source, marker) {
  const start = source.indexOf(marker);
  assert.ok(start >= 0, `av.js must contain ${marker}`);
  const open = source.indexOf('{', start + marker.length);
  assert.ok(open >= 0, `${marker} must open a block`);
  return blockAt(source, open);
}

// One `name: ...` property of the editor's returned object, up to its comma.
function propertyOf(source, name) {
  const start = source.indexOf(`${name}:`);
  assert.ok(start >= 0, `the editor must expose ${name}`);
  let depth = 0;
  for (let index = start; index < source.length; index += 1) {
    const char = source[index];
    if (char === '{' || char === '(' || char === '[') {
      depth += 1;
    } else if (char === '}' || char === ')' || char === ']') {
      depth -= 1;
    } else if (char === ',' && depth === 0) {
      return source.slice(start, index + 1);
    }
  }
  return source.slice(start);
}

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
  // No edit, speed 1: both lengths read the same, so the line says "Durée".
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

// --- av.js wiring --------------------------------------------------------

test('av.js branche les calculs de plage sur ses fonctions pures', () => {
  assert.match(av, /from '\.\/clip-range\.js'/);
  for (const name of [
    'clampSelectionToRange',
    'clipKeptDuration',
    'clipRangePlaceholders',
    'clipResultDuration',
    'selectionRange',
  ]) {
    assert.ok(av.includes(name), `av.js must call ${name}`);
  }
});

test('les champs de découpe sont rafraîchis à chaque clip affiché', () => {
  const showClip = blockAfter(av, 'async function showClip(clip)');
  assert.match(showClip, /editedClipId = clip\.id;[\s\S]{0,900}syncClipRange\(\);/);
  assert.match(showClip, /if \(!clip\) \{[\s\S]{0,120}syncClipRange\(\);/);

  const sync = blockAfter(av, '  syncClipRange = () =>');
  assert.match(sync, /clipRangePlaceholders\(displayedClip\(\), duration\)/);
  assert.match(sync, /startField\.placeholder = placeholders\.start;/);
  assert.match(sync, /endField\.placeholder = placeholders\.end;/);

  // A trim changes the clip without replacing it: the model change refreshes
  // the fields too.
  const montageChange = blockAfter(av, 'onChange: () =>');
  assert.match(montageChange, /syncClipRange\(\);/);
});

test('la sélection de l’éditeur est bornée à la plage du clip', () => {
  const setSelection = blockAfter(av, 'function setSelection(next)');
  assert.match(setSelection, /clampSelectionToRange\(next, selectionRange\(displayedClip\(\), duration\)\)/);
  assert.doesNotMatch(setSelection, /clamp\(Math\.min\(next\[0\], next\[1\]\), 0, duration\)/);

  // Typed fields and "Début ici" / "Fin ici" go through `setSelection`.
  assert.match(blockAfter(av, 'function typedSelection()'), /setSelection\(\[from, to\]\)/);
  assert.match(blockAfter(av, 'function markSelection(side)'), /setSelection\(/);
});

test('le résumé du média et la ligne de résultat suivent le clip', () => {
  const durations = blockAfter(av, 'function displayedDurations()');
  assert.match(durations, /clipKeptDuration\(clip\)/);
  assert.match(durations, /clipResultDuration\(clip\)/);

  const mediaFacts = blockAfter(av, 'function mediaFacts()');
  assert.match(mediaFacts, /const summary = displayedDurations\(\);/);
  assert.match(mediaFacts, /duration: summary\.source,/);
  assert.match(mediaFacts, /resultDuration: summary\.result,/);
  assert.doesNotMatch(mediaFacts, /resultDuration: outputDuration\(edit\.segments, edit\.speed\)/);

  const line = blockAfter(av, 'function syncResultLine()');
  assert.match(line, /displayedDurations\(\)/);
  assert.ok(line.includes('Durée\\u00A0: ${sourceClock}'), 'one value when the edit keeps the whole range');
  assert.ok(
    line.includes('Résultat\\u00A0: ${resultClock} (au lieu de ${sourceClock})'),
    'the result is compared with the clip range, not the source duration',
  );
  assert.equal((line.match(/formatClock\(duration\)/g) || []).length, 0);

  assert.match(blockAfter(av, 'function afterChange()'), /syncResultLine\(\);/);
  assert.match(blockAfter(av, 'async function showClip(clip)'), /syncResultLine\(\);/);
});

test('la sauvegarde du clip ne réécrit pas une recette identique', () => {
  const save = blockAfter(av, 'function saveEditedClip()');
  const compareAt = save.indexOf('JSON.stringify(next) !== JSON.stringify(clip.edit ?? null)');
  const callAt = save.indexOf('montageTimeline.setClipEdit(clip.id, next)');
  assert.ok(compareAt >= 0, 'the recipe must be compared before it is stored');
  assert.ok(callAt > compareAt, 'setClipEdit is only called for a changed recipe');
  assert.match(
    save,
    /if \(JSON\.stringify\(next\) !== JSON\.stringify\(clip\.edit \?\? null\) && !montageTimeline\.setClipEdit\(clip\.id, next\)\) \{[\s\S]{0,80}return false;/,
  );
});

test('un commit refusé annule le changement et prévient', () => {
  const commit = blockAfter(av, 'function commit()');
  assert.match(commit, /if \(!saveEditedClip\(\)\) \{/);
  const noticeAt = commit.indexOf('refuseClipEdit();');
  const restoreAt = commit.indexOf('restore(historyIndex);');
  assert.ok(noticeAt >= 0, 'a refused commit must notify');
  assert.ok(restoreAt > noticeAt, 'the refused change is undone after the notice');
  assert.match(commit, /restore\(historyIndex\);[\s\S]{0,40}return;/);

  const refuse = blockAfter(av, 'function refuseClipEdit()');
  assert.ok(
    refuse.includes(
      'Ce clip ne tient plus à sa place avec ce réglage : il chevaucherait le clip suivant ou dépasserait la durée du montage.',
    ),
    'the refusal text must reach the user',
  );
  assert.match(refuse, /notify\([\s\S]{0,240}, true\);/);
});

test('un retour d’historique refusé revient à l’index précédent', () => {
  const restore = blockAfter(av, 'function restore(index)');
  assert.match(restore, /const previous = historyIndex;/);
  assert.match(restore, /if \(!saveEditedClip\(\)\) \{/);
  assert.match(restore, /refuseClipEdit\(\);/);
  assert.match(restore, /historyIndex = previous;/);
  assert.match(restore, /edit = JSON\.parse\(history\[previous\]\);/);
});

test('choisir un clip de l’autre type prévient une seule fois', () => {
  const onSelect = blockAfter(av, 'onSelect: (clip) =>');
  assert.match(onSelect, /clip\.track !== kind/);
  assert.equal((onSelect.match(/\bnotify\(/g) || []).length, 1);
  assert.ok(
    onSelect.includes(
      'Les outils modifient le clip affiché ; ce clip son se déplace, se coupe ou se supprime sur la frise.',
    ),
  );
  assert.ok(
    onSelect.includes(
      'Les outils modifient le son affiché ; ce clip vidéo se déplace, se coupe ou se supprime sur la frise.',
    ),
  );
});

test('l’éditeur expose keepSources sans l’appeler en composant', () => {
  const canUndoAt = av.indexOf('canUndo: () =>');
  assert.ok(canUndoAt >= 0, 'the editor must return its state');
  const editor = blockAt(av, av.lastIndexOf('return {', canUndoAt));

  const keep = propertyOf(editor, 'keepSources');
  assert.match(keep, /montageTimeline\.keepSources\(\)/);

  const payload = propertyOf(editor, 'montagePayload');
  assert.match(payload, /composePayload\(options\)/);
  assert.doesNotMatch(payload, /keepSources/);
});
