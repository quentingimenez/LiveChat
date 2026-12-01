// Live board items (no DOM, unit-tested in dev/tests/board-live.test.mjs).
//
// A live has no file: the board shows a LIVE badge with the last status its
// platform gave (`liveStatus`: `online` / `offline`, `null` when never
// checked), and a launch refreshes that status. See docs/directs-live.md.

export const LIVE_STATUS_LABELS = { online: 'En direct', offline: 'Hors ligne' };

export function isLive(item) {
  return Boolean(item && item.media && item.media.kind === 'live');
}

// `{ label, status, title }` for a live item, `null` for any other media.
export function liveBadge(item) {
  if (!isLive(item)) {
    return null;
  }
  const status = item.liveStatus === 'online' || item.liveStatus === 'offline' ? item.liveStatus : 'unknown';
  return { label: 'LIVE', status, title: LIVE_STATUS_LABELS[status] || 'Direct' };
}

// The status a launch revealed: the server checked the live before playing it.
// `null` when the answer says nothing about the live (a failed check, a
// refused action).
export function liveStatusAfterTrigger(response) {
  if (!response) {
    return null;
  }
  if (response.ok) {
    return 'online';
  }
  return response.reason === 'live_offline' ? 'offline' : null;
}
