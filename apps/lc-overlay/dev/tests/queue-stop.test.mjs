// « Arrêter pour la guilde » names the media the board shows as playing. The
// server then stops that media only: if the guild already moved on to the next
// one, nothing is stopped for the others.

import assert from 'node:assert/strict';
import test from 'node:test';
import { requestGuildStop, stopRequest } from '../../web/app/core/queue-stop.js';

// A shell that records what it is asked and answers `answer`.
function shell(answer = { ok: true }) {
  const calls = [];
  const invoke = async (command, args) => {
    calls.push({ command, args });
    return answer;
  };
  return { calls, invoke };
}

test('la demande d’arrêt nomme la guilde et le média en cours', () => {
  assert.deepEqual(stopRequest('g1', { id: 'job-7', title: 'Clip' }), { guildId: 'g1', jobId: 'job-7' });
  assert.deepEqual(stopRequest('g1', { id: ' job-7 ' }), { guildId: 'g1', jobId: 'job-7' });
});

test('sans média en cours, il n’y a rien à demander', () => {
  for (const playing of [null, undefined, {}, { id: '' }, { id: '   ' }, { id: 12 }]) {
    assert.equal(stopRequest('g1', playing), null, JSON.stringify(playing));
  }
});

test('sans guilde, il n’y a rien à demander', () => {
  for (const guildId of [null, undefined, '', 7]) {
    assert.equal(stopRequest(guildId, { id: 'job-7' }), null, JSON.stringify(guildId));
  }
});

test('le bouton demande au shell l’arrêt du média nommé et rend sa réponse', async () => {
  const { calls, invoke } = shell({ ok: false, reason: 'socket_unavailable' });
  const response = await requestGuildStop('g1', { id: 'job-7' }, invoke);
  assert.deepEqual(calls, [{ command: 'media_board_stop', args: { payload: { guildId: 'g1', jobId: 'job-7' } } }]);
  assert.deepEqual(response, { ok: false, reason: 'socket_unavailable' });
});

test('sans média en cours, le shell n’est pas sollicité', async () => {
  // An unnamed stop would stop whatever the guild plays by then.
  const { calls, invoke } = shell();
  assert.equal(await requestGuildStop('g1', null, invoke), null);
  assert.equal(await requestGuildStop(null, { id: 'job-7' }, invoke), null);
  assert.deepEqual(calls, []);
});
