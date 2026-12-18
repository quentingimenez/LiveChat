// Sends one message to the private Discord channel of the alerts, through the
// webhook in DISCORD_ALERT_WEBHOOK (a GitHub secret). Used by uptime-check.mjs
// and by the `notify` job of the nightlies:
//
//   node scripts/ci/notify-discord.mjs "<message>"
//
// The webhook URL is a credential: it never appears in an error or a log, and
// a message never pings anyone (allowed_mentions empty).
import { pathToFileURL } from 'node:url';

/** Body of the webhook call. */
export function buildPayload(content) {
  return { content: String(content).slice(0, 2000), allowed_mentions: { parse: [] } };
}

/** Posts `content`; throws an error that never contains the webhook URL. */
export async function sendDiscord(webhook, content, fetchImpl = fetch) {
  if (!webhook) {
    throw new Error('DISCORD_ALERT_WEBHOOK is not set');
  }
  let response;
  try {
    response = await fetchImpl(webhook, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(buildPayload(content)),
      signal: AbortSignal.timeout(10_000),
    });
  } catch {
    throw new Error('the Discord webhook could not be reached');
  }
  if (!response.ok) {
    throw new Error(`the Discord webhook answered HTTP ${response.status}`);
  }
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  const message = process.argv.slice(2).join(' ').trim();
  if (!message) {
    console.error('usage: node scripts/ci/notify-discord.mjs "<message>"');
    process.exit(2);
  }
  try {
    await sendDiscord(process.env.DISCORD_ALERT_WEBHOOK, message);
    console.log('Discord message sent');
  } catch (error) {
    console.error(error.message);
    process.exit(1);
  }
}
