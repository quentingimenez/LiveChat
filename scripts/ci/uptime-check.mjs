// Outside probe of the production server, run every 10 minutes by
// .github/workflows/uptime.yml: reads /health (LIVECHAT_HEALTH_URL, a secret),
// and tells the private Discord channel when the server is unreachable, when a
// dependency is down, or when its backups are late (`backup: stale`).
//
// One message when a problem starts or changes, a reminder every 6 hours while
// it lasts, one message when it is over. The state of the previous run lives in
// UPTIME_STATE (a JSON file the workflow keeps in the Actions cache). When the
// message cannot be sent, the previous state is kept so the next run tries
// again, and the run fails.
//
// The probed URL is a secret of a public repository: it never appears in a
// message nor in the output.
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { pathToFileURL } from 'node:url';

import { sendDiscord } from './notify-discord.mjs';

/** Time between two reminders of the same problem. */
export const REMINDER_MS = 6 * 3600_000;

/** Dependencies of /health that can be `down`, in report order. */
const DEPENDENCIES = ['db', 'discord', 'engine'];

const LABELS = {
  unreachable: 'serveur injoignable',
  db: 'base de données en panne',
  discord: 'bot Discord déconnecté',
  engine: 'moteur de lecture arrêté',
  backup: 'sauvegarde en retard',
};

/** State of the server from one probe result: `{ key, problems }`. */
export function evaluate(result) {
  if (!result?.ok || result.body === null || typeof result.body !== 'object') {
    return { key: 'unreachable', problems: ['unreachable'] };
  }
  const body = result.body;
  const problems = DEPENDENCIES.filter((name) => body[name] === 'down');
  if (body.backup === 'stale') problems.push('backup');
  return { key: problems.length === 0 ? 'ok' : problems.join(','), problems };
}

/**
 * What to send, from the previous state and the current evaluation.
 * Returns `{ state, message }`; `message` is null or `{ kind, durationMs }`
 * with kind `alert`, `changed`, `reminder` or `recovered`.
 */
export function decide(previous, current, now) {
  const wasBad = previous && previous.key !== 'ok';
  if (current.key === 'ok') {
    if (wasBad) {
      return {
        state: { key: 'ok', since: now, lastAlert: null },
        message: { kind: 'recovered', durationMs: now - previous.since },
      };
    }
    return { state: { key: 'ok', since: previous?.since ?? now, lastAlert: null }, message: null };
  }
  if (!wasBad) {
    return { state: { key: current.key, since: now, lastAlert: now }, message: { kind: 'alert', durationMs: 0 } };
  }
  if (previous.key !== current.key) {
    return {
      state: { key: current.key, since: previous.since, lastAlert: now },
      message: { kind: 'changed', durationMs: now - previous.since },
    };
  }
  if (now - previous.lastAlert >= REMINDER_MS) {
    return {
      state: { ...previous, lastAlert: now },
      message: { kind: 'reminder', durationMs: now - previous.since },
    };
  }
  return { state: previous, message: null };
}

function duration(ms) {
  const minutes = Math.max(0, Math.round(ms / 60_000));
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest === 0 ? `${hours} h` : `${hours} h ${rest} min`;
}

/** French text of a message. Never holds the probed URL. */
export function formatMessage(message, current) {
  const what = current.problems.map((name) => LABELS[name] ?? name).join(', ');
  switch (message.kind) {
    case 'recovered':
      return `🟢 LiveChat : rétabli après ${duration(message.durationMs)}.`;
    case 'reminder':
      return `⏰ LiveChat : toujours ${what}, depuis ${duration(message.durationMs)}.`;
    case 'changed':
      return `🔴 LiveChat : ${what} (problème en cours depuis ${duration(message.durationMs)}).`;
    default:
      return `🔴 LiveChat : ${what}.`;
  }
}

/**
 * Reads /health up to `tries` times, `waitMs` apart, until it is healthy.
 * Returns `{ ok: true, body }` or `{ ok: false }`: the error text is dropped,
 * it may hold the URL.
 */
export async function probe(fetchHealth, { tries = 3, waitMs = 30_000, sleep = defaultSleep } = {}) {
  let last = { ok: false };
  for (let attempt = 1; attempt <= tries; attempt += 1) {
    try {
      last = { ok: true, body: await fetchHealth() };
    } catch {
      last = { ok: false };
    }
    if (evaluate(last).key === 'ok') return last;
    if (attempt < tries) await sleep(waitMs);
  }
  return last;
}

function defaultSleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * One run: probe, decide, send. Returns `{ state, sendFailed }`; when the send
 * fails, `state` is the previous one so that the next run sends again.
 */
export async function runOnce({ previous, now, probe: probeHealth, send }) {
  const current = evaluate(await probeHealth());
  const { state, message } = decide(previous, current, now);
  if (!message) return { state, sendFailed: false };
  try {
    await send(formatMessage(message, current));
    return { state, sendFailed: false };
  } catch (error) {
    console.error(`alert not sent: ${error.message}`);
    return { state: previous, sendFailed: true };
  }
}

async function fetchHealth(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(10_000) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.json();
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  const url = process.env.LIVECHAT_HEALTH_URL;
  const webhook = process.env.DISCORD_ALERT_WEBHOOK;
  const statePath = process.env.UPTIME_STATE || '.uptime/state.json';
  if (!url || !webhook) {
    console.error('LIVECHAT_HEALTH_URL and DISCORD_ALERT_WEBHOOK must be set');
    process.exit(1);
  }
  let previous = null;
  if (existsSync(statePath)) {
    try {
      previous = JSON.parse(readFileSync(statePath, 'utf8'));
    } catch {
      previous = null;
    }
  }
  const result = await runOnce({
    previous,
    now: Date.now(),
    probe: () => probe(() => fetchHealth(url)),
    send: (text) => sendDiscord(webhook, text),
  });
  if (result.state) {
    mkdirSync(dirname(statePath), { recursive: true });
    writeFileSync(statePath, `${JSON.stringify(result.state)}\n`);
  }
  console.log(`state: ${result.state?.key ?? previous?.key ?? 'unknown'}`);
  process.exit(result.sendFailed ? 1 : 0);
}
