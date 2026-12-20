// Protects deploy/uptime/worker.mjs, the Cloudflare Worker that probes the
// production server, and its wrangler.jsonc:
//
// - each scheduled run reads the previous state from KV, so a problem alerts
//   once and not at every run, and stores the new one only when it changed
//   (the free plan counts the writes);
// - an alert that Discord refused stays pending and the run is marked failed;
// - neither the probed URL nor the webhook reaches the log;
// - the Worker has no public address, and no identifier of the account or of
//   the server is in the repository.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

import { run } from './worker.mjs';
import worker from './worker.mjs';

const T0 = Date.parse('2026-12-20T13:00:00Z');
const TEN_MINUTES = 10 * 60_000;
const HEALTH = 'https://live.example.invalid/health';
const WEBHOOK = 'https://discord.example.invalid/api/webhooks/1/token';
const healthy = { status: 'ok', db: 'ok', discord: 'ok', engine: 'ok', backup: 'ok' };

function harness({ stored = null } = {}) {
  const world = {
    stored,
    writes: 0,
    health: () => Response.json(healthy),
    discord: () => new Response(null, { status: 204 }),
    messages: [],
    probes: 0,
    lines: [],
  };
  const env = {
    LIVECHAT_HEALTH_URL: HEALTH,
    DISCORD_ALERT_WEBHOOK: WEBHOOK,
    UPTIME_STATE: {
      get: async () => world.stored,
      put: async (_key, value) => {
        world.writes += 1;
        world.stored = value;
      },
    },
  };
  const fetchImpl = async (url, init) => {
    if (url === HEALTH) {
      world.probes += 1;
      assert.equal(init.cache, 'no-store', 'a cached answer would hide an outage');
      return world.health();
    }
    assert.equal(url, WEBHOOK, 'only the two configured addresses are called');
    const response = world.discord();
    if (response.ok) world.messages.push(JSON.parse(init.body).content);
    return response;
  };
  world.run = (now, overrides = {}) =>
    run({ ...env, ...overrides }, now, { fetchImpl, sleep: async () => {}, log: (line) => world.lines.push(line) });
  return world;
}

test('a problem alerts once across runs, then its end is told', async () => {
  const world = harness();
  await world.run(T0);
  assert.deepEqual(world.messages, [], 'nothing while all is well');

  world.health = () => new Response('bad gateway', { status: 502 });
  await world.run(T0 + TEN_MINUTES);
  await world.run(T0 + 2 * TEN_MINUTES);
  assert.equal(world.messages.length, 1, 'the second run remembers the alert');
  assert.match(world.messages[0], /injoignable/);

  world.health = () => Response.json(healthy);
  await world.run(T0 + 3 * TEN_MINUTES);
  assert.equal(world.messages.length, 2);
  assert.match(world.messages[1], /rétabli après 20 min/);
});

test('the state is written only when it changes', async () => {
  const world = harness();
  for (let i = 0; i < 4; i += 1) await world.run(T0 + i * TEN_MINUTES);
  assert.equal(world.writes, 1, 'healthy runs after the first write nothing');
  world.health = () => Response.json({ ...healthy, backup: 'stale' });
  for (let i = 4; i < 8; i += 1) await world.run(T0 + i * TEN_MINUTES);
  assert.equal(world.writes, 2, 'a lasting problem is written once');
});

test('a failed probe is tried three times before the alert', async () => {
  const world = harness();
  world.health = () => {
    throw new Error('connection refused');
  };
  await world.run(T0);
  assert.equal(world.probes, 3);
  assert.equal(world.messages.length, 1);
});

test('an alert Discord refused fails the run and goes out at the next one', async () => {
  const world = harness();
  world.health = () => new Response(null, { status: 503 });
  world.discord = () => new Response(null, { status: 500 });
  await assert.rejects(world.run(T0), /alert not sent/);
  assert.equal(world.writes, 0);

  world.discord = () => new Response(null, { status: 204 });
  await world.run(T0 + TEN_MINUTES);
  assert.equal(world.messages.length, 1);
});

test('an unreadable state starts over instead of stopping the probe', async () => {
  for (const stored of ['{oops', '"text"', '42', '[]', '{}', '{"key":"unreachable"}']) {
    const world = harness({ stored });
    world.health = () => new Response(null, { status: 503 });
    await world.run(T0);
    assert.equal(world.messages.length, 1, stored);
    assert.equal(JSON.parse(world.stored).since, T0, stored);
  }
});

test('a missing setting is named and nothing is probed', async () => {
  for (const name of ['LIVECHAT_HEALTH_URL', 'DISCORD_ALERT_WEBHOOK']) {
    const world = harness();
    await assert.rejects(world.run(T0, { [name]: undefined }), new RegExp(name));
    assert.equal(world.probes, 0);
  }
});

test('the log says the state, never an address', async () => {
  const world = harness();
  world.health = () => {
    throw new Error(`cannot reach ${HEALTH}`);
  };
  await world.run(T0);
  world.discord = () => {
    throw new Error(`cannot reach ${WEBHOOK}`);
  };
  world.health = () => Response.json(healthy);
  const error = await world.run(T0 + TEN_MINUTES).then(() => null, (reason) => reason);
  assert.ok(error);
  const output = [...world.lines, error.message].join('\n');
  assert.match(output, /state: unreachable/);
  assert.ok(!output.includes('example.invalid'), output);
});

test('an error status is an outage even with a healthy body', async () => {
  const world = harness();
  world.health = () => Response.json(healthy, { status: 502 });
  await world.run(T0);
  assert.match(world.messages[0] ?? '', /injoignable/);
});

test('the Worker runs on its schedule and answers no request', async (t) => {
  assert.equal(worker.fetch, undefined);
  t.mock.method(console, 'log', () => {});
  t.mock.method(globalThis, 'fetch', async () => Response.json(healthy));
  const stored = [];
  const env = {
    LIVECHAT_HEALTH_URL: HEALTH,
    DISCORD_ALERT_WEBHOOK: WEBHOOK,
    UPTIME_STATE: { get: async () => null, put: async (_key, value) => stored.push(JSON.parse(value)) },
  };
  await worker.scheduled({ scheduledTime: T0 }, env);
  assert.deepEqual(stored, [{ key: 'ok', since: T0, lastAlert: null }]);
});

test('wrangler.jsonc: every 10 minutes, no public address, no identifier', () => {
  const text = readFileSync(new URL('./wrangler.jsonc', import.meta.url), 'utf8');
  const config = JSON.parse(text.replace(/^\s*\/\/.*$/gm, ''));
  assert.equal(config.main, 'worker.mjs');
  assert.deepEqual(config.triggers, { crons: ['*/10 * * * *'] });
  assert.equal(config.workers_dev, false);
  assert.equal(config.preview_urls, false);
  assert.equal(config.routes ?? config.route, undefined);
  assert.deepEqual(config.kv_namespaces, [{ binding: 'UPTIME_STATE' }]);
  assert.deepEqual(config.secrets.required, ['LIVECHAT_HEALTH_URL', 'DISCORD_ALERT_WEBHOOK']);
  // This flag would send the probe through the public edge, where Bot Fight
  // Mode stops it: without it, a fetch to our own zone goes to the origin.
  assert.ok(!(config.compatibility_flags ?? []).includes('global_fetch_strictly_public'));
  assert.equal(config.account_id, undefined);
  assert.equal(config.vars, undefined);
});
