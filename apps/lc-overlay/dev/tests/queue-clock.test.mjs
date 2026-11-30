// What the queue clock must show, and the guarantee that the fast tick updates
// it in place instead of rebuilding the queue view (a rebuild closed the open
// history and dropped keyboard focus).

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { queueClock } from '../../web/app/core/queue-clock.js';

const NOW = Date.parse('2026-11-20T21:00:00.000Z');
const startedAgo = (seconds) => new Date(NOW - seconds * 1000).toISOString();
const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');

test('l’horloge affiche le temps écoulé et la durée totale', () => {
  const clock = queueClock({ startedAt: startedAgo(10), durationSec: 30 }, NOW);
  assert.equal(clock.text, '0:10 / 0:30');
  assert.ok(Math.abs(clock.ratio - 1 / 3) < 0.001);
});

test('l’horloge s’arrête à la durée du média', () => {
  const clock = queueClock({ startedAt: startedAgo(90), durationSec: 30 }, NOW);
  assert.equal(clock.text, '0:30 / 0:30');
  assert.equal(clock.ratio, 1);
});

test('sans début connu, l’horloge reste à zéro', () => {
  const clock = queueClock({ durationSec: 30 }, NOW);
  assert.equal(clock.text, '0:00 / 0:30');
  assert.equal(clock.ratio, 0);
});

test('une durée absente ou nulle ne fait pas diviser par zéro', () => {
  for (const durationSec of [0, null, undefined, Number.NaN, 'nope']) {
    const clock = queueClock({ startedAt: startedAgo(5), durationSec }, NOW);
    assert.equal(clock.text, '0:00 / 0:00');
    assert.equal(clock.ratio, 0);
  }
});

test('aucun média en lecture : horloge neutre', () => {
  assert.deepEqual(queueClock(null, NOW), { text: '0:00 / 0:00', ratio: 0, elapsed: 0, duration: 0, anchored: false });
});

test('le battement rapide met à jour le temps, pas toute la vue', () => {
  const main = readFileSync(new URL('../../web/app/main.js', import.meta.url), 'utf8');
  const block = main.match(/setInterval\(\(\) => \{[\s\S]*?tickQueueClock\(\);[\s\S]*?\}, 250\);/);
  assert.ok(block, 'le battement de 250 ms appelle tickQueueClock');
  const tickBlock = block[0].slice(block[0].lastIndexOf('setInterval('));
  assert.match(tickBlock, /state\.page === 'guild'/);
  // The on-air bar also lives on the Board tab: gating the tick on the queue
  // tab froze its seek track while the media was playing.
  assert.doesNotMatch(tickBlock, /state\.tab/);
  assert.doesNotMatch(block[0], /renderView\(\)/);
  // The overlay countdown refreshes every 200 ms: a one-second tick made the
  // queue text lag behind it by up to a second.
  assert.ok(!/tickQueueClock[\s\S]*?\}, 1000\)/.test(main), 'le tic ne revient pas à une seconde');
});

test('le rafraîchissement sur indice suit le démarrage de près', () => {
  const main = readFileSync(new URL('../../web/app/main.js', import.meta.url), 'utf8');
  const hint = main.match(/queueHintTimer = setTimeout\(refreshQueueAutomatically, (\d+)\)/);
  assert.ok(hint, 'l’indice de file planifie un rafraîchissement');
  // The overlay starts the media at once: a long debounce left the queue card
  // on the previous media for half a second.
  assert.ok(Number(hint[1]) <= 250, `délai d’indice trop long : ${hint[1]} ms`);
});

test('la barre à l’antenne expose ses cibles, la carte file n’a plus d’horloge', () => {
  const queue = readFileSync(new URL('../../web/app/views/queue.js', import.meta.url), 'utf8');
  assert.match(queue, /'data-onair-time': ''/);
  assert.match(queue, /'data-onair-progress': ''/);
  assert.doesNotMatch(queue, /'data-queue-clock': ''/);
  assert.doesNotMatch(queue, /'data-queue-progress': ''/);
  assert.doesNotMatch(queue, /class: 'progress'/);
  assert.match(queue, /open: historyOpen/);
});

test('la position de la barre est exacte, sans arrondi au pourcentage', () => {
  const clock = queueClock({ startedAt: startedAgo(10), durationSec: 30 }, NOW);
  assert.equal(clock.elapsed, 10);
  assert.equal(clock.duration, 30);
  assert.equal(clock.anchored, true);
  assert.equal(clock.ratio, 1 / 3);
});

test('la piste à l’antenne avance en continu au lieu de sauter à chaque tic', () => {
  const css = read('styles/queue.css');
  const fill = css.match(/\.onair-seekbar-fill \{[\s\S]*?\r?\n\}/);
  assert.ok(fill, 'la règle .onair-seekbar-fill existe');
  assert.match(fill[0], /transition: transform 250ms linear;/);

  const queue = read('views/queue.js');
  assert.match(queue, /onAirFill\.style\.transform = `scaleX\(\$\{clock\.ratio\}\)`/);
  // No width-driven fill: the pending counter may animate its slot, not the
  // playback position.
  assert.doesNotMatch(queue, /onAirFill\.style\.width =/);
  assert.doesNotMatch(queue, /data-queue-progress/);
});

test('la piste reste animée quand les animations système sont réduites', () => {
  const css = read('styles/queue.css');
  // The fill reports progress: freezing it would hide how far playback is.
  const reduced = css.match(/@media \(prefers-reduced-motion: reduce\) \{[\s\S]*?\r?\n\}/);
  assert.ok(reduced, 'le bloc prefers-reduced-motion existe');
  assert.match(reduced[0], /\.onair-seekbar-fill/);
  assert.match(reduced[0], /transition: transform 250ms linear !important;/);
});

test('le battement pose la position exacte de la piste', () => {
  const queue = read('views/queue.js');
  const tick = queue.match(/export function tickQueueClock\([\s\S]*?\r?\n\}/);
  assert.ok(tick, 'tickQueueClock est exporté');
  assert.match(tick[0], /onAirFill\.style\.transform = `scaleX\(\$\{clock\.ratio\}\)`/);
  assert.doesNotMatch(tick[0], /data-queue-progress/);
  assert.doesNotMatch(tick[0], /\.style\.width/);
});

test('la fin de file suit durationCs quand le serveur l’envoie', async () => {
  // 640 cs arrive avec `durationSec: 7` (son plafond pour les clients
  // historiques) : l'horloge et le rafraîchissement de fin de file comptent
  // 6,4 s, pas les 7 s arrondies.
  const playing = { startedAt: startedAgo(1), durationSec: 7, durationCs: 640 };
  const clock = queueClock(playing, NOW);
  assert.equal(clock.duration, 6.4, 'la file compte la durée exacte, pas les 7 s arrondies');
  assert.equal(clock.text, '0:01 / 0:06');

  const { queueEndTiming, QUEUE_END_REFRESH_MARGIN_MS } = await import('../../web/app/core/queue-clock.js');
  const timing = queueEndTiming(playing, NOW);
  assert.deepEqual(timing, { endAtMs: Date.parse(playing.startedAt) + 6400, remainingMs: 5400 });
  assert.equal(
    timing.remainingMs + QUEUE_END_REFRESH_MARGIN_MS,
    6900,
    'le rafraîchissement part 1,5 s après 6,4 s, pas après 7 s',
  );
});

test('une duréeCs invalide ne change pas la durée de la file', () => {
  for (const durationCs of ['640', '6.5', 6.5, 0, -40, null]) {
    const clock = queueClock({ startedAt: startedAgo(10), durationSec: 7, durationCs }, NOW);
    assert.equal(clock.duration, 7, `durationCs=${JSON.stringify(durationCs)} retombe sur durationSec`);
  }
});

test('le rafraîchissement de fin de file utilise la durée exacte', () => {
  const data = read('data.js');
  const block = data.match(/function scheduleQueueEndRefresh\(\)[\s\S]*?\n\}/);
  assert.ok(block, 'scheduleQueueEndRefresh est défini');
  assert.match(block[0], /queueEndTiming\(playing\)/);
  assert.match(block[0], /QUEUE_END_REFRESH_MARGIN_MS/);
});
