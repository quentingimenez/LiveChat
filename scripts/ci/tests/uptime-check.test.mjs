// Protects scripts/ci/uptime-check.mjs and scripts/ci/notify-discord.mjs, the
// outside probe of the production server (.github/workflows/uptime.yml):
//
// - what /health says becomes one state: unreachable, a dependency down, or a
//   backup gone stale (the server keeps `status: ok` for that one);
// - one message when a problem starts or changes, a reminder every 6 hours
//   while it lasts, one message when it is over, nothing while all is well;
// - a few failed probes in a row are needed before "unreachable" (a deploy
//   stops the server for a few seconds);
// - the messages never carry the probed URL nor ping anyone.
//
// ci-gate runs this file from a checkout reduced to the root and scripts/ci:
// it reads nothing else.
import test from 'node:test';
import assert from 'node:assert/strict';

import { decide, evaluate, formatMessage, probe, REMINDER_MS, runOnce } from '../uptime-check.mjs';
import { buildPayload, sendDiscord } from '../notify-discord.mjs';

const T0 = Date.parse('2026-12-17T20:00:00Z');
const MINUTE = 60_000;
const healthy = { status: 'ok', db: 'ok', discord: 'ok', engine: 'ok', backup: 'ok' };

test('a healthy answer is ok, an older server without backup key too', () => {
  assert.deepEqual(evaluate({ ok: true, body: healthy }), { key: 'ok', problems: [] });
  const older = { ...healthy };
  delete older.backup;
  assert.deepEqual(evaluate({ ok: true, body: older }), { key: 'ok', problems: [] });
  assert.equal(evaluate({ ok: true, body: { ...healthy, engine: 'disabled', backup: 'disabled' } }).key, 'ok');
});

test('no answer or an unreadable one is unreachable', () => {
  assert.deepEqual(evaluate({ ok: false }), { key: 'unreachable', problems: ['unreachable'] });
  assert.equal(evaluate({ ok: true, body: null }).key, 'unreachable');
  assert.equal(evaluate({ ok: true, body: 'oops' }).key, 'unreachable');
});

test('every dependency down and a stale backup are named, in a fixed order', () => {
  const body = { ...healthy, status: 'degraded', engine: 'down', db: 'down', backup: 'stale' };
  assert.deepEqual(evaluate({ ok: true, body }), { key: 'db,engine,backup', problems: ['db', 'engine', 'backup'] });
  assert.equal(evaluate({ ok: true, body: { ...healthy, backup: 'stale' } }).key, 'backup');
  assert.equal(evaluate({ ok: true, body: { ...healthy, status: 'degraded', discord: 'down' } }).key, 'discord');
});

test('nothing is sent while all is well, the first run included', () => {
  const ok = evaluate({ ok: true, body: healthy });
  let step = decide(null, ok, T0);
  assert.equal(step.message, null);
  step = decide(step.state, ok, T0 + 10 * MINUTE);
  assert.equal(step.message, null);
});

test('a problem alerts once, then reminds every 6 hours, then reports the recovery', () => {
  const ok = evaluate({ ok: true, body: healthy });
  const down = evaluate({ ok: false });
  let step = decide(decide(null, ok, T0).state, down, T0);
  assert.equal(step.message?.kind, 'alert');
  const since = step.state.since;
  step = decide(step.state, down, T0 + 10 * MINUTE);
  assert.equal(step.message, null, 'no repeat 10 minutes later');
  step = decide(step.state, down, T0 + REMINDER_MS - 1);
  assert.equal(step.message, null, 'one millisecond before the reminder');
  step = decide(step.state, down, T0 + REMINDER_MS);
  assert.equal(step.message?.kind, 'reminder', 'reminder at 6 hours exactly');
  assert.equal(step.state.since, since, 'a reminder keeps the start of the problem');
  step = decide(step.state, down, T0 + REMINDER_MS + 10 * MINUTE);
  assert.equal(step.message, null, 'the next reminder counts from the last one');
  step = decide(step.state, ok, T0 + REMINDER_MS + 20 * MINUTE);
  assert.equal(step.message?.kind, 'recovered');
  assert.equal(step.message.durationMs, REMINDER_MS + 20 * MINUTE);
  step = decide(step.state, ok, T0 + REMINDER_MS + 30 * MINUTE);
  assert.equal(step.message, null, 'nothing after the recovery');
});

test('a problem that changes alerts again and keeps its start', () => {
  const degraded = evaluate({ ok: true, body: { ...healthy, status: 'degraded', db: 'down' } });
  const down = evaluate({ ok: false });
  let step = decide(null, degraded, T0);
  assert.equal(step.message?.kind, 'alert', 'a first run that finds a problem alerts');
  step = decide(step.state, down, T0 + 10 * MINUTE);
  assert.equal(step.message?.kind, 'changed');
  assert.equal(step.state.since, T0);
});

test('the messages name the problem in French, without the URL and without pings', () => {
  const url = 'https://live.example.invalid/health';
  const down = evaluate({ ok: false });
  const stale = evaluate({ ok: true, body: { ...healthy, backup: 'stale' } });
  const both = evaluate({ ok: true, body: { ...healthy, status: 'degraded', discord: 'down', backup: 'stale' } });
  const texts = [
    formatMessage({ kind: 'alert' }, down),
    formatMessage({ kind: 'alert' }, stale),
    formatMessage({ kind: 'changed' }, both),
    formatMessage({ kind: 'reminder', durationMs: 6 * 3600_000 }, down),
    formatMessage({ kind: 'recovered', durationMs: 42 * MINUTE }, evaluate({ ok: true, body: healthy })),
  ];
  assert.match(texts[0], /injoignable/);
  assert.match(texts[1], /sauvegarde en retard/);
  assert.match(texts[2], /bot Discord/);
  assert.match(texts[2], /sauvegarde en retard/);
  assert.match(texts[3], /depuis 6 h/);
  assert.match(texts[4], /rétabli après 42 min/);
  for (const text of texts) {
    assert.ok(!text.includes('example.invalid'), text);
    assert.ok(!text.includes('@everyone') && !text.includes('@here'), text);
  }
  assert.deepEqual(buildPayload('hello @everyone').allowed_mentions, { parse: [] });
});

test('the probe tries again before calling the server unreachable', async () => {
  const answers = [new Error('connect refused'), new Error('connect refused'), healthy];
  const calls = [];
  const result = await probe(
    async () => {
      calls.push('fetch');
      const next = answers.shift();
      if (next instanceof Error) throw next;
      return next;
    },
    { tries: 3, waitMs: 0, sleep: async () => {} },
  );
  assert.deepEqual(result, { ok: true, body: healthy });
  assert.equal(calls.length, 3);

  let count = 0;
  const failed = await probe(
    async () => {
      count += 1;
      throw new Error(`fetch failed for https://secret.example.invalid/health`);
    },
    { tries: 3, waitMs: 0, sleep: async () => {} },
  );
  assert.deepEqual(failed, { ok: false }, 'the error text, which may hold the URL, is dropped');
  assert.equal(count, 3);
});

test('a degraded answer is probed again, a healthy one is not', async () => {
  const answers = [{ ...healthy, status: 'degraded', db: 'down' }, healthy];
  let count = 0;
  const result = await probe(async () => {
    count += 1;
    return answers.shift();
  }, { tries: 3, waitMs: 0, sleep: async () => {} });
  assert.equal(evaluate(result).key, 'ok');
  assert.equal(count, 2);
});

test('a run sends what decide asks and keeps the alert pending when Discord fails', async () => {
  const sent = [];
  const down = { probe: async () => ({ ok: false }), send: async (text) => sent.push(text) };
  const first = await runOnce({ previous: null, now: T0, ...down });
  assert.equal(sent.length, 1);
  assert.equal(first.state.key, 'unreachable');
  assert.equal(first.sendFailed, false);

  const failing = await runOnce({
    previous: null,
    now: T0,
    probe: async () => ({ ok: false }),
    send: async () => {
      throw new Error('webhook 500');
    },
  });
  assert.equal(failing.sendFailed, true);
  assert.equal(failing.state, null, 'the previous state is kept so the next run alerts again');
});

test('sendDiscord posts the payload and hides the webhook in its errors', async () => {
  const webhook = 'https://discord.example.invalid/api/webhooks/1/token';
  const requests = [];
  await sendDiscord(webhook, 'hello', async (url, init) => {
    requests.push({ url, init });
    return { ok: true, status: 204 };
  });
  assert.equal(requests[0].url, webhook);
  assert.equal(requests[0].init.method, 'POST');
  assert.deepEqual(JSON.parse(requests[0].init.body), { content: 'hello', allowed_mentions: { parse: [] } });
  await assert.rejects(
    sendDiscord(webhook, 'hello', async () => ({ ok: false, status: 500 })),
    (error) => error.message.includes('500') && !error.message.includes('token'),
  );
  await assert.rejects(
    sendDiscord(webhook, 'hello', async () => {
      throw new Error(`connect failed ${webhook}`);
    }),
    (error) => !error.message.includes('token'),
  );
  await assert.rejects(sendDiscord('', 'hello', async () => ({ ok: true })), /DISCORD_ALERT_WEBHOOK/);
});
