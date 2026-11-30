// Ce que la file doit afficher pendant une pause partagée : l’ancre de reprise
// doit rester la position gelée par le serveur (pause média Windows ou bouton
// « Pause pour tous » de la board), et la piste à l’antenne doit se figer puis
// repartir de cette position. La carte « en cours » de la file n’affiche plus
// d’horloge ni de progression : le transport vit dans le footer.

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import * as queueClockModule from '../../web/app/core/queue-clock.js';

const { queueClock, resumedPlaying } = queueClockModule;
const NOW = Date.parse('2026-11-20T21:00:00.000Z');
const startedAgo = (seconds) => new Date(NOW - seconds * 1000).toISOString();
const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const playing = (seconds = 2) => ({ startedAt: startedAgo(seconds), durationSec: 30 });

test('une pause fige l’horloge à la position gelée par le serveur', () => {
  const clock = queueClock(playing(2), NOW, { paused: true, remainingMs: 18_000 });
  assert.equal(clock.elapsed, 12);
  assert.equal(clock.ratio, 0.4);
  assert.equal(clock.text, '0:12 / 0:30');
});

test('l’horloge figée ne bouge plus, quel que soit le temps qui passe', () => {
  const pause = { paused: true, remainingMs: 18_000 };
  const first = queueClock(playing(2), NOW, pause);
  const later = queueClock(playing(2), NOW + 60_000, pause);
  assert.deepEqual(later, first);
});

test('le temps restant est borné à la durée du média', () => {
  const atStart = queueClock(playing(2), NOW, { paused: true, remainingMs: 30_000 });
  assert.equal(atStart.elapsed, 0);
  assert.equal(atStart.ratio, 0);
  const atEnd = queueClock(playing(2), NOW, { paused: true, remainingMs: -5_000 });
  assert.equal(atEnd.elapsed, 30);
  assert.equal(atEnd.ratio, 1);
});

test('hors pause, l’horloge repart de l’heure courante', () => {
  const resumed = queueClock(playing(2), NOW, { paused: false, remainingMs: 18_000 });
  assert.equal(resumed.elapsed, 2);
  assert.equal(resumed.ratio, 2 / 30);
});

test('la reprise ancre la barre sur la position gelée sans attendre la relecture', () => {
  const before = { id: 'j0', title: 'Chat qui tombe', startedAt: startedAgo(2), durationSec: 30 };
  const resumed = resumedPlaying(before, 12, NOW);
  assert.equal(resumed.startedAt, new Date(NOW - 12_000).toISOString());
  // The frozen position is kept, and the original snapshot is not mutated.
  assert.equal(resumed.id, 'j0');
  assert.equal(resumed.title, 'Chat qui tombe');
  assert.equal(before.startedAt, startedAgo(2));
  const clock = queueClock(resumed, NOW);
  assert.equal(clock.elapsed, 12);
  assert.equal(clock.ratio, 0.4);
  assert.equal(clock.text, '0:12 / 0:30');
});

test('une position de reprise inconnue laisse la file intacte', () => {
  const before = playing(2);
  assert.equal(resumedPlaying(before, null, NOW), before);
  assert.equal(resumedPlaying(before, Number.NaN, NOW), before);
});

test('la file branche la pause sur l’ancre et la relecture', () => {
  const queue = read('views/queue.js');
  assert.match(queue, /pausedRemainingMs/);
  // A resume shifts `startedAt`: the read must supersede one already in flight,
  // and it must not repaint the queue when the bar resumed locally (that would
  // reset the running transition); without a frozen position it has to repaint.
  assert.match(queue, /loadQueue\(\{[^}]*fresh: true[^}]*render: !resumed[^}]*\}\)/);
  assert.match(queue, /resumeReloadPending = !resumed/);
  assert.match(read('data.js'), /options\.fresh === true/);
  assert.match(read('data.js'), /options\.render !== false/);
  const tick = queue.match(/export function tickQueueClock\([\s\S]*?\r?\n\}/);
  assert.ok(tick, 'tickQueueClock est exporté');
  assert.match(tick[0], /onAirFill\.style\.transform/);
  assert.match(queue, /resumedPlaying\(playing, frozenElapsed, now\)/);
  assert.match(queue, /resumeQueueAnimation\(frozen\)/);
});

test('la pause est réconciliée avant de repeindre la barre', () => {
  const queue = read('views/queue.js');
  const listener = queue.slice(
    queue.indexOf("document.addEventListener('livechat:guilds-updated'"),
    queue.indexOf("document.addEventListener('livechat:guild-mute-changed'"),
  );
  assert.ok(
    listener.indexOf('syncQueuePause()') < listener.indexOf('renderOnAir()'),
    'syncQueuePause doit ancrer la reprise avant renderOnAir',
  );
  // Pausing must not disable the fill transition: snapping to the server's
  // frozen ratio is the jump the bar avoids; the 250 ms slide absorbs it.
  assert.doesNotMatch(queue, /classList\.toggle\('is-instant', pause\.paused\)/);
});
