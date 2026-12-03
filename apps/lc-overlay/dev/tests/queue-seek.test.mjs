// Ce que la piste de seek de la barre « à l'antenne » doit calculer : un clic
// au milieu vise le milieu du job, les bords restent dans [0, 1] même quand le
// pointeur sort de la piste, et un élément pas encore mesuré ne produit ni NaN
// ni position négative.
//
// Le test vérifie aussi la structure en deux lignes (média au-dessus,
// commandes de transport en dessous) et le spinner hors flux, qui ne doit pas
// décaler les contrôles.

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { seekRatioFromPointer } from '../../web/app/core/queue-seek.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const track = { left: 100, width: 400 };

test('le milieu de la piste vaut la moitié du média', () => {
  assert.equal(seekRatioFromPointer(300, track), 0.5);
});

test('les bords de la piste valent 0 et 1', () => {
  assert.equal(seekRatioFromPointer(100, track), 0);
  assert.equal(seekRatioFromPointer(500, track), 1);
});

test('un pointeur hors de la piste est ramené dans les bornes', () => {
  assert.equal(seekRatioFromPointer(0, track), 0);
  assert.equal(seekRatioFromPointer(900, track), 1);
});

test('une piste sans largeur ou un pointeur inconnu visent le début', () => {
  assert.equal(seekRatioFromPointer(300, { left: 10, width: 0 }), 0);
  assert.equal(seekRatioFromPointer(300, null), 0);
  assert.equal(seekRatioFromPointer(Number.NaN, track), 0);
});

test('la barre suit deux lignes et le groupe de droite est centré', () => {
  const queue = read('views/queue.js');
  const topStart = queue.indexOf("class: 'onair-row onair-row-top'");
  const bottomStart = queue.indexOf("class: 'onair-row onair-row-bottom'");
  const sideStart = queue.indexOf("class: 'onair-side'");
  const top = queue.slice(topStart, bottomStart);
  const bottom = queue.slice(bottomStart, sideStart);
  const side = queue.slice(sideStart, queue.indexOf('bar.replaceChildren'));
  assert.ok(topStart >= 0 && bottomStart > topStart && sideStart > bottomStart);
  assert.ok(top.indexOf("class: 'pulse'") < top.indexOf("class: 'title ellipsis'"));
  assert.ok(top.indexOf("class: 'title ellipsis'") < top.indexOf('onair-author'));
  assert.ok(bottom.indexOf("'data-onair-time'") < bottom.indexOf("seekButton('seek-back'"));
  assert.ok(bottom.indexOf("seekButton('seek-back'") < bottom.indexOf('pauseButton()'));
  assert.ok(bottom.indexOf('pauseButton()') < bottom.indexOf("seekButton('seek-forward'"));
  assert.ok(bottom.indexOf("seekButton('seek-forward'") < bottom.indexOf('seekBar(playing, visualRatio)'));
  assert.ok(side.indexOf('meta') < side.indexOf('...stopButtons()'));
  assert.match(queue, /function onAirTimeText\(clock\)/);
  assert.match(queue, /Temps actuel \/ temps total/);
  assert.doesNotMatch(queue, /Temps actuel \/ temps restant/);
  assert.match(queue, /const elapsed = Math\.min\(total, Math\.max\(0, Math\.round\(clock\.elapsed\)\)\)/);
  assert.match(queue, /formatDuration\(total\) \|\| '0:00'/);
  assert.doesNotMatch(queue, /Cliquer pour déplacer la lecture/);
  const css = read('styles/queue.css');
  assert.match(css, /\.onair-main\s*\{[^}]*flex-direction: column;/);
  assert.match(css, /\.onair-layout\s*\{[^}]*align-items: center;/);
  assert.match(css, /\.onair-side\s*\{[^}]*align-items: center;/);
  assert.doesNotMatch(css, /\.onair-seekbar\s*\{[^}]*flex: 1 0 100%/);
  assert.match(css, /\.onair-seekbar\s*\{[^}]*flex: 1 1 120px/);
  assert.match(css, /\.onair-seekbar-fill\s*\{[^}]*transition: transform 250ms linear/);
  assert.match(css, /\.onair-seekbar-fill\.is-instant\s*\{[^}]*transition: none !important/);
  assert.match(
    css,
    /@media \(prefers-reduced-motion: reduce\) \{[\s\S]*?\.onair-seekbar-fill\s*\{[^}]*transition: transform 250ms linear !important/,
  );
  assert.match(css, /\.onair-row-top \.badge\s*\{[^}]*height: 18px/);
});

test('les pas de seek viennent des réglages de l’appareil', () => {
  const queue = read('views/queue.js');
  assert.match(queue, /import \{ seekStepSeconds \} from '\.\.\/core\/device-settings\.js'/);
  assert.match(queue, /const \{ backSec, forwardSec \} = seekStepSeconds\(\)/);
  assert.match(queue, /seekButton\('seek-back', `Reculer de \$\{backSec\} secondes/);
  assert.match(queue, /seekButton\('seek-forward', `Avancer de \$\{forwardSec\} secondes/);
  assert.match(queue, /deltaSec: -backSec/);
  assert.match(queue, /deltaSec: forwardSec/);
  assert.doesNotMatch(queue, /`−\$\{backSec\} s`/);
  assert.doesNotMatch(queue, /`\+\$\{forwardSec\} s`/);
});

test('les boutons de déplacement sont des icônes et la pause est entre eux', () => {
  const queue = read('views/queue.js');
  const dom = read('core/dom.js');
  assert.match(queue, /function seekButton\(iconName, title, deltaSec\)/);
  assert.match(queue, /icon\(iconName\)/);
  assert.match(queue, /'aria-label': title/);
  assert.match(queue, /seekButton\('seek-back'/);
  assert.match(queue, /seekButton\('seek-forward'/);
  assert.doesNotMatch(queue, /paused \? 'Reprendre pour tous' : 'Pause pour tous'/);
  assert.match(dom, /'seek-back':/);
  assert.match(dom, /'seek-forward':/);
  assert.match(dom, /FILLED = new Set\(\['play', 'stop', 'seek-back', 'seek-forward'\]\)/);
});

test('la piste se règle au glissement et pas seulement au clic', () => {
  const queue = read('views/queue.js');
  const bar = queue.slice(queue.indexOf('function seekBar('), queue.indexOf('async function seekGuild('));
  assert.match(bar, /onPointerDown: \(event\) =>/);
  assert.match(bar, /setPointerCapture\?\.\(event\.pointerId\)/);
  assert.match(bar, /addEventListener\('pointermove', move\)/);
  assert.match(bar, /addEventListener\('pointerup', finish\)/);
  assert.match(bar, /pointercancel/);
  assert.match(bar, /fill\.classList\.add\('is-instant'\)/);
  assert.match(bar, /fill\.classList\.remove\('is-instant'\)/);
  assert.doesNotMatch(bar, /onClick: \(event\) => \{\s*const ratio/);
  assert.match(queue, /let onAirDragging = false/);
  assert.match(queue, /if \(!onAirDragging\) \{\s*onAirFill\.style\.transform/);
});

test('un rendu reprend la position visible au lieu de sauter', () => {
  const queue = read('views/queue.js');
  const render = queue.slice(queue.indexOf('export function renderOnAir()'), queue.indexOf('bar.replaceChildren(layout)'));
  assert.match(queue, /function onAirVisualRatio\(\)/);
  assert.match(queue, /getComputedStyle\(fill\)\.transform/);
  assert.match(render, /const visualRatio = playing\.id === onAirJobId \? onAirVisualRatio\(\) : null/);
  assert.match(render, /seekBar\(playing, visualRatio\)/);
  assert.match(queue, /const initialRatio = Number\.isFinite\(visualRatio\) \? visualRatio : clock\.ratio/);
  assert.match(queue, /style: `transform:scaleX\(\$\{initialRatio\}\)`/);
  // The first paint keeps the visible ratio, then the fill joins the live clock
  // on the next frame: no jump, and no bar left behind when a pause stops ticks.
  assert.match(
    queue,
    /requestAnimationFrame\(\(\) => \{\s*if \(fill\.isConnected\) \{\s*fill\.style\.transform = `scaleX\(\$\{clock\.ratio\}\)`/,
  );
  // The rebuild only happens after the visible ratio has been read.
  assert.ok(
    queue.indexOf('const visualRatio = playing.id') < queue.indexOf('bar.replaceChildren(layout)'),
  );
});

test('le badge de pause ne fait pas grandir la barre', () => {
  const css = read('styles/queue.css');
  assert.match(css, /\.onair-row-top \.badge\s*\{[^}]*height: 18px/);
  assert.match(css, /\.onair-row-top \.badge\s*\{[^}]*line-height: 16px/);
});

test('le compteur d’attente ne réserve de place qu’avec des médias', () => {
  const queue = read('views/queue.js');
  const css = read('styles/queue.css');
  assert.match(queue, /onair-pending-slot/);
  assert.match(queue, /animatePending = lastPendingCount === 0 && pendingCount > 0/);
  assert.match(queue, /const target = Math\.ceil\(pendingSlot\.getBoundingClientRect\(\)\.width\)/);
  assert.match(
    queue,
    /void pendingSlot\.offsetWidth;[\s\S]*?pendingSlot\.style\.transition = '';\s*pendingSlot\.style\.width = `\$\{target\}px`;\s*pendingSlot\.classList\.add\('is-visible'\)/,
  );
  assert.match(queue, /Math\.ceil\(pendingText\.getBoundingClientRect\(\)\.width\)/);
  assert.match(queue, /pendingSlot\.removeAttribute\('aria-hidden'\)/);
  assert.match(queue, /pendingSlot\.setAttribute\('aria-hidden', 'true'\)/);
  assert.match(css, /\.onair-pending-slot\s*\{[^}]*width: 0/);
  assert.match(css, /\.onair-pending-slot\s*\{[^}]*transition: width 200ms/);
  assert.match(css, /\.onair-pending\s*\{[^}]*max-width: 14rem/);
  assert.match(css, /\.onair-pending\s*\{[^}]*text-overflow: ellipsis/);
  assert.match(css, /prefers-reduced-motion: reduce\)[\s\S]*?\.onair-pending-slot\s*\{[^}]*transition: width 200ms/);
  assert.doesNotMatch(css, /width: 128px/);
});

test('le spinner des pas de seek ne prend pas de place dans le flux', () => {
  const loading = read('styles/loading.css');
  assert.match(
    loading,
    /\.onair \.onair-seek\[data-pending='true'\]::after\s*\{[^}]*position: absolute;/,
  );
  assert.match(loading, /\.onair \.onair-seek\[data-pending='true'\]::after\s*\{[^}]*margin: auto;/);
  assert.match(loading, /\.onair \.onair-seek\[data-pending='true'\]\s*\{[^}]*color: transparent;/);
});
