// Start offset of an audio/video board item, source-level contracts.
//
// The field follows the player position, even when a value is stored: the
// stored value stays written next to it and is never rewritten by the reader.
// Replacing it takes a second, explicit click. The value is saved on
// the board item (shared by everyone) and the media itself is untouched — the
// server only sends the offset with the job.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const board = read('views/board.js');
const mediaDetail = read('views/media-detail.js').replace(/\r\n/g, '\n');
const detailCss = read('styles/media-detail.css');

function nestedBody(name, source = board) {
  const match = new RegExp(`\\n  function ${name}\\([^)]*\\) \\{([\\s\\S]*?)\\n  \\}`).exec(source);
  assert.ok(match, `no body for ${name}`);
  return match[1];
}

test('the board detail receives the player so the field can follow it', () => {
  assert.match(board, /detailBody: \(player\) => detailBody\(item, player\)/);
  assert.match(board, /function detailBody\(item, player\) \{/);
  assert.match(mediaDetail, /const info = detailColumn\(desc, built\.player\);/);
  assert.match(mediaDetail, /const next = detailColumn\(desc, page\._player\);/);
});

test('the offset row only exists for an editable audio or video, on one compact line', () => {
  // A live is joined where its stream is: it never gets a start.
  assert.match(board, /if \(!isImage && !isLive\(item\) && item\.canEdit\) \{\s*fact\('Départ', startOffsetField\(\)\);\s*\}/);
  assert.match(board, /function startOffsetField\(\) \{/);
  assert.match(detailCss, /\.hp-page-facts \.hp-offset \{[\s\S]*?flex-wrap: nowrap;/);
  assert.match(detailCss, /\.hp-page-facts \.hp-offset \.start-offset \{[\s\S]*?width: 64px;/);
  assert.match(detailCss, /\.hp-page-facts \.hp-offset-stored \{/);
  assert.doesNotMatch(detailCss, /hp-offset-dot/);
  // The behaviour is implicit: no hint sentence next to the field.
  assert.doesNotMatch(board, /hp-offset-hint/);
});

test('the field follows the player, a stored value is never rewritten by it', () => {
  const field = nestedBody('startOffsetField');
  assert.match(field, /const saved = item\.startOffsetSec \?\? null;/);
  // The stored departure is written explicitly next to the live field.
  assert.match(field, /const stored = saved === null\s*\? null\s*: h\('span', \{ class: 'hp-offset-stored'/);
  assert.match(field, /formatStartOffset\(saved\)/);
  // Two decimals always: a missing trailing zero would shift the right-aligned
  // text on almost every other paint.
  assert.match(field, /const fixed = \(value\) => Number\(value\)\.toFixed\(2\);/);
  assert.match(field, /value: draft \? draft\.value : player \? fixed\(live\(\)\) : saved !== null \? fixed\(saved\) : ''/);
  assert.match(field, /const text = fixed\(value\);/);
  // The input itself moves at 30 fps: no overlay, no fade to restart.
  assert.match(field, /const PAINT_MS = 33;/);
  assert.match(field, /force\.type !== 'timeupdate'/);
  assert.match(field, /now - lastPaint >= PAINT_MS/);
  assert.match(
    field,
    /if \(confirming === null && !startOffsetDraft && document\.activeElement !== input\) \{\s*const value = live\(\);/,
  );
  // Saving without a draft reads the player at the click, not the last value
  // the live refresh wrote into the field.
  assert.match(field, /const candidate = \(\) => \(startOffsetDraft \? parse\(\) : player \? live\(\) : parse\(\)\);/);
  assert.match(field, /step: '0\.01'/);
  assert.match(field, /inputmode: 'decimal'/);
  assert.match(field, /Math\.round\(Math\.max\(0, duration - 0\.01\) \* 100\) \/ 100/);
  assert.match(field, /const events = \['timeupdate', 'seeking', 'seeked', 'loadedmetadata', 'durationchange'\];/);
  // The frame loop reads every frame; the field repaints at 33 ms.
  assert.match(field, /const tick = \(\) => \{\s*syncLive\(\);\s*frame = requestAnimationFrame\(tick\);\s*\};/);
  assert.match(field, /frame = requestAnimationFrame\(tick\);/);
  assert.match(field, /cancelAnimationFrame\(frame\);/);
});

test('replacing a stored offset requires an explicit confirmation', () => {
  const field = nestedBody('startOffsetField');
  assert.match(field, /replaceButton = actionButton\('Remplacer par la position actuelle', 'refresh', \(\) => \{[\s\S]*?confirm\(value\);/);
  assert.match(field, /confirming = value;[\s\S]*?input\.value = fixed\(value\);\s*renderActions\(\);/);
  assert.match(field, /`Confirmer le départ à \$\{formatStartOffset\(confirming\)\}`,\s*'check',\s*\(\) => save\(confirming\)/);
  assert.match(field, /actionButton\('Annuler le remplacement', 'close', cancel\)/);
  assert.match(field, /confirming = null;[\s\S]*?input\.value = player \? fixed\(live\(\)\) : saved !== null \? fixed\(saved\) : '';/);
  // The reader event handler never calls save: only the confirm icon does.
  const live = field.slice(field.indexOf('const syncLive = (force = false) => {'), field.indexOf('const events ='));
  assert.doesNotMatch(live, /\bsave\(/, 'the moving reader never persists');
});

test('the reader listeners are attached only after the initial sync', () => {
  const field = nestedBody('startOffsetField');
  const syncAt = field.indexOf('syncLive();');
  const attachAt = field.indexOf('player.addEventListener(event, syncLive)');
  assert.ok(syncAt >= 0, 'the field must sync once before attaching listeners');
  assert.ok(attachAt >= 0, 'the field must follow the reader');
  // The first sync runs while the field is still detached: it prunes the
  // listeners of a field that left the DOM, so attaching before it would
  // silently freeze the field on its initial value.
  assert.ok(attachAt > syncAt, 'attaching before the initial sync loses the listeners');
  assert.equal(
    (field.match(/player\.addEventListener\(event, syncLive\)/g) || []).length,
    1,
    'the listeners are attached exactly once',
  );
});

test('saving sends startOffsetSec on the board item and clearing sends null', () => {
  const field = nestedBody('startOffsetField');
  assert.match(field, /\{ startOffsetSec: value \}/);
  assert.match(field, /item\.startOffsetSec = body\.item && 'startOffsetSec' in body\.item \? body\.item\.startOffsetSec : value;/);
  assert.match(field, /actionButton\('Effacer le départ enregistré', 'close', \(\) => save\(null\)\)/);
  assert.match(field, /notify\('Média modifié\.'\);[\s\S]*?syncDetail\(\);/);
});
