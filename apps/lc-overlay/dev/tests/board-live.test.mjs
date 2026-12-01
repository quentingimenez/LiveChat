// A live board item shows a LIVE badge with the last status its platform gave,
// and that status follows what a launch found out.

import assert from 'node:assert/strict';
import test from 'node:test';

import { isLive, liveBadge, liveStatusAfterTrigger } from '../../web/app/core/live.js';

const live = (liveStatus) => ({ id: 'i', media: { kind: 'live' }, liveStatus });

test('only a live item is a live', () => {
  assert.equal(isLive(live('online')), true);
  assert.equal(isLive({ media: { kind: 'video' } }), false);
  assert.equal(isLive(null), false);
});

test('the badge tells online from offline', () => {
  assert.deepEqual(liveBadge(live('online')), { label: 'LIVE', status: 'online', title: 'En direct' });
  assert.deepEqual(liveBadge(live('offline')), { label: 'LIVE', status: 'offline', title: 'Hors ligne' });
  assert.equal(liveBadge(live(null)).status, 'unknown');
  assert.equal(liveBadge(live('weird')).status, 'unknown');
  assert.equal(liveBadge({ media: { kind: 'video' } }), null);
});

test('a launch updates what the board knows of the live', () => {
  assert.equal(liveStatusAfterTrigger({ ok: true, outcome: 'playing' }), 'online');
  assert.equal(liveStatusAfterTrigger({ ok: false, reason: 'live_offline' }), 'offline');
  // A failed check says nothing about the live itself.
  assert.equal(liveStatusAfterTrigger({ ok: false, reason: 'live_check_failed' }), null);
  assert.equal(liveStatusAfterTrigger(null), null);
});
