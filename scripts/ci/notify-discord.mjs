// Sends one message to the private Discord channel of the alerts, through the
// webhook in DISCORD_ALERT_WEBHOOK (a GitHub secret). Used by the `notify` job
// of the nightlies:
//
//   node scripts/ci/notify-discord.mjs "<message>"
import { pathToFileURL } from 'node:url';

import { sendDiscord } from './discord.mjs';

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
