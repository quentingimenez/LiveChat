// Posts one message to the private Discord channel of the alerts. Used by
// notify-discord.mjs (GitHub nightlies) and by the uptime Worker
// (deploy/uptime/worker.mjs): no Node import here, the Worker bundles it.
//
// The webhook URL is a credential: it never appears in an error, and a message
// never pings anyone (allowed_mentions empty).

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
