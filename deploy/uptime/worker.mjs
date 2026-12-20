// Outside probe of the production server (AUD-A5-014), a Cloudflare Worker run
// every 10 minutes by the cron of wrangler.jsonc. It reads /health and tells
// the private Discord channel what changed (probe.mjs).
//
// Why not a GitHub workflow: Bot Fight Mode challenges the GitHub runners, and
// GitHub starts a `*/10` schedule only every few hours. A fetch from a Worker to
// its own zone goes to the origin, past the security settings of the zone; a
// host or a tunnel that is off still answers an error, seen as unreachable.
//
// Settings: the secrets LIVECHAT_HEALTH_URL and DISCORD_ALERT_WEBHOOK, and the
// KV namespace UPTIME_STATE, which holds the state of the previous run. Set-up:
// docs/rust/packaging.md §7.3.
import { sendDiscord } from '../../scripts/ci/discord.mjs';
import { probe, runOnce } from './probe.mjs';

const STATE_KEY = 'state';

/** The state of the previous run; null when there is none or it is unreadable. */
function parseState(text) {
  try {
    const state = JSON.parse(text);
    return typeof state?.key === 'string' && Number.isFinite(state.since) ? state : null;
  } catch {
    return null;
  }
}

async function fetchHealth(url, fetchImpl) {
  const response = await fetchImpl(url, { cache: 'no-store', signal: AbortSignal.timeout(10_000) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.json();
}

/** One scheduled run. Throws when the alert could not be sent: the run shows as failed. */
export async function run(env, now, { fetchImpl = (...args) => fetch(...args), sleep, log = console.log } = {}) {
  for (const name of ['LIVECHAT_HEALTH_URL', 'DISCORD_ALERT_WEBHOOK']) {
    if (!env[name]) throw new Error(`${name} is not set`);
  }
  const stored = await env.UPTIME_STATE.get(STATE_KEY);
  const { state, sendFailed } = await runOnce({
    previous: parseState(stored),
    now,
    probe: () => probe(() => fetchHealth(env.LIVECHAT_HEALTH_URL, fetchImpl), { sleep }),
    send: (text) => sendDiscord(env.DISCORD_ALERT_WEBHOOK, text, fetchImpl),
  });
  if (sendFailed) throw new Error('alert not sent, the next run tries again');
  const text = JSON.stringify(state);
  if (text !== stored) await env.UPTIME_STATE.put(STATE_KEY, text);
  log(`state: ${state.key}`);
}

export default {
  async scheduled(controller, env) {
    await run(env, controller.scheduledTime);
  },
};
