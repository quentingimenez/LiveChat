// Soundboard tab — the playback bars move on a line, like the other bars.
//
// What this file protects, over views/soundboard.js and the recorder of the
// shell in helpers/soundboard-harness.mjs:
//  - the bar of the control room and the bar of a pad follow the position the
//    engine publishes with a scale (`transform: scaleX`), never with a width:
//    a width change is laid out at each push and moves the bar in steps;
//  - the stylesheet interpolates between two pushes with a linear transition
//    as long as the engine's publish period, so the bar moves at a constant
//    speed whatever the display or a background tab does with animation
//    frames; reduced motion keeps it (it is status, as the on-air bar's);
//  - a pause freezes the bar where it is, a resume goes on from there, and a
//    stop, a replay or a new sound put it back without sliding backwards:
//    only a forward move is interpolated;
//  - a bar painted for the first time (the tab opens on a sound already
//    playing) starts at its position instead of sliding from empty.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness } from './helpers/soundboard-harness.mjs';

const harness = await createSoundboardHarness();
after(() => harness.dom.restore());
const { emit, viewRoot, open, pad } = harness;
await import('../../web/app/views/board.js');

beforeEach(() => {
  harness.reset();
});

const playback = (...voices) => ({
  playing: voices.map(([itemId, positionMs, durationMs, paused = false]) => ({ itemId, positionMs, durationMs, paused })),
  mode: 'cut',
});
const push = (...voices) => emit('overlay://soundboard-playback', playback(...voices));
const topFill = () => viewRoot.querySelector('.sb-now-fill');
const padFill = (itemId) => pad(itemId).querySelector('.sb-pad-progress-fill');
const scaleOf = (node) => {
  const match = /^scaleX\(([^)]+)\)$/.exec(node.style.transform);
  assert.ok(match, `a scale was expected, got "${node.style.transform}"`);
  return Number(match[1]);
};
const isInstant = (node) => node.classList.contains('is-instant');

const css = readFileSync(new URL('../../web/app/styles/soundboard.css', import.meta.url), 'utf8');
// The first rule whose selector list holds `selector`.
const rule = (selector) => {
  for (const [, selectors, body] of css.matchAll(/([^{}]+)\{([^}]*)\}/g)) {
    if (selectors.split(',').some((part) => part.trim() === selector)) {
      return body;
    }
  }
  assert.fail(`${selector} has no rule`);
};

test('both bars follow the position with a scale, not a width', async () => {
  await open();
  push(['s-boom', 1500, 3000]);
  assert.equal(scaleOf(topFill()), 0.5);
  assert.equal(scaleOf(padFill('s-boom')), 0.5);
  assert.ok(!topFill().style.width, 'a width would move the bar in steps');
  assert.ok(!padFill('s-boom').style.width);
  push(['s-boom', 2250, 3000]);
  assert.equal(scaleOf(topFill()), 0.75);
  assert.equal(scaleOf(padFill('s-boom')), 0.75);
});

test('the ratio is not rounded to a whole percent', async () => {
  await open();
  push(['s-boom', 1000, 3000]);
  assert.ok(Math.abs(scaleOf(topFill()) - 1 / 3) < 1e-9);
  assert.ok(Math.abs(scaleOf(padFill('s-boom')) - 1 / 3) < 1e-9);
});

test('a forward move is interpolated: the bar keeps its transition', async () => {
  await open();
  push(['s-boom', 300, 3000]);
  push(['s-boom', 400, 3000]);
  push(['s-boom', 500, 3000]);
  assert.ok(!isInstant(topFill()));
  assert.ok(!isInstant(padFill('s-boom')));
});

test('a pause freezes the bar and a resume goes on from there', async () => {
  await open();
  push(['s-boom', 1000, 3000]);
  push(['s-boom', 1100, 3000]);
  push(['s-boom', 1100, 3000, true]);
  assert.ok(Math.abs(scaleOf(topFill()) - 1100 / 3000) < 1e-9);
  assert.ok(!isInstant(topFill()), 'the freeze is not a jump');
  push(['s-boom', 1100, 3000, false]);
  push(['s-boom', 1200, 3000]);
  assert.ok(Math.abs(scaleOf(topFill()) - 1200 / 3000) < 1e-9);
  assert.ok(!isInstant(topFill()));
  assert.ok(!isInstant(padFill('s-boom')));
});

test('a stop puts the bars back at once instead of sliding back', async () => {
  await open();
  push(['s-boom', 2700, 3000]);
  push();
  assert.equal(scaleOf(topFill()), 0);
  assert.equal(scaleOf(padFill('s-boom')), 0);
  assert.ok(isInstant(topFill()));
  assert.ok(isInstant(padFill('s-boom')));
});

test('a replay starts again from the left without sliding back', async () => {
  await open();
  push(['s-boom', 2700, 3000]);
  push(['s-boom', 0, 3000]);
  assert.equal(scaleOf(topFill()), 0);
  assert.ok(isInstant(topFill()));
  assert.ok(isInstant(padFill('s-boom')));
  // The next push moves forward again: the transition is back.
  push(['s-boom', 100, 3000]);
  assert.ok(!isInstant(topFill()));
  assert.ok(!isInstant(padFill('s-boom')));
});

test('a new sound replacing a longer played one starts at its own position', async () => {
  await open();
  push(['s-boom', 2700, 3000]);
  push(['s-door', 0, 4000]);
  assert.equal(scaleOf(topFill()), 0);
  assert.ok(isInstant(topFill()));
  assert.equal(scaleOf(padFill('s-boom')), 0);
  assert.equal(scaleOf(padFill('s-door')), 0);
});

test('another sound further along does not slide the control room bar either', async () => {
  await open();
  push(['s-boom', 1000, 3000]);
  push(['s-boom', 1100, 3000]);
  assert.ok(!isInstant(topFill()));
  // The newer sound is further along (75 % against 37 %): the bar still jumps.
  push(['s-boom', 1100, 3000], ['s-door', 3000, 4000]);
  assert.equal(scaleOf(topFill()), 0.75);
  assert.ok(isInstant(topFill()));
});

test('a bar painted for the first time starts at its position', async () => {
  await open();
  push(['s-boom', 1500, 3000]);
  assert.equal(scaleOf(topFill()), 0.5);
  assert.ok(isInstant(topFill()), 'the first paint does not slide from empty');
  assert.ok(isInstant(padFill('s-boom')));
  push(['s-boom', 1600, 3000]);
  assert.ok(!isInstant(topFill()));
});

test('a pad that is not playing keeps an empty bar', async () => {
  await open();
  push(['s-boom', 1500, 3000]);
  assert.equal(scaleOf(padFill('s-bruh')), 0);
});

test('overlapping sounds each have their own bar', async () => {
  await open();
  push(['s-boom', 1500, 3000], ['s-door', 1000, 4000]);
  assert.equal(scaleOf(padFill('s-boom')), 0.5);
  assert.equal(scaleOf(padFill('s-door')), 0.25);
});

test('the stylesheet interpolates the bars linearly over the engine publish period', () => {
  const engine = readFileSync(new URL('../../src/soundboard/engine.rs', import.meta.url), 'utf8');
  const period = Number(/pub const PUBLISH_EVERY_MS: u64 = (\d+);/.exec(engine)[1]);
  for (const selector of ['.sb-now-fill', '.sb-pad-progress-fill']) {
    const body = rule(selector);
    const transition = /transition:\s*transform\s+(\d+)ms\s+linear/.exec(body);
    assert.ok(transition, `${selector} needs a linear transform transition`);
    assert.equal(Number(transition[1]), period, `${selector} covers one push, no more, no less`);
    assert.match(body, /transform-origin:\s*left/);
    assert.match(body, /width:\s*100%/);
  }
  for (const selector of ['.sb-now-fill.is-instant', '.sb-pad-progress-fill.is-instant']) {
    assert.match(rule(selector), /transition:\s*none\s*!important/);
  }
});

test('reduced motion keeps the bars interpolated', () => {
  const block = css.slice(css.indexOf('@media (prefers-reduced-motion: reduce)'));
  for (const selector of ['.sb-now-fill', '.sb-pad-progress-fill']) {
    assert.ok(block.includes(selector), `${selector} is not covered by the reduced-motion block`);
  }
  assert.match(block, /transition:\s*transform\s+\d+ms\s+linear\s*!important/);
});
