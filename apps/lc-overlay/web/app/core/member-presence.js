// Presence of a guild member, as the admin members list shows it.

import { relativeTime } from './format.js';

// A muted overlay closes its socket, so the server sees it offline. For this
// device the reason is known: say so instead of a last-seen time.
export function memberPresence(member, { selfMuted = false } = {}) {
  if (member.connected) {
    return { online: true, label: 'En ligne' };
  }
  if (member.isSelf && selfMuted) {
    return { online: false, label: 'Guilde coupée ici' };
  }
  return { online: false, label: relativeTime(member.lastSeenAt) };
}
