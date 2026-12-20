// Protects scripts/ci/discord.mjs, the Discord message of the alerts (nightlies
// and uptime Worker): it pings nobody, and the webhook stays out of its errors.
//
// ci-gate runs this file from a checkout reduced to the root and scripts/ci:
// it reads nothing else.
import test from 'node:test';
import assert from 'node:assert/strict';

import { buildPayload, sendDiscord } from '../discord.mjs';

test('a message pings nobody and fits the Discord limit', () => {
  assert.deepEqual(buildPayload('hello @everyone').allowed_mentions, { parse: [] });
  assert.equal(buildPayload('x'.repeat(2001)).content.length, 2000);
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
