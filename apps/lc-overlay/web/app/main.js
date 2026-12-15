// LiveChat — main application of the overlay (window "board").
//
// ES modules without build step or dependency (CSP `script-src 'self'`). A
// guild token never leaves the Rust shell: every REST call goes through the
// `guild_api` command. No remote data is injected as HTML: the DOM is built
// node by node (`h`).
//
// Layout of `web/app/`:
// - `core/`  : IPC, DOM helpers, shared state, REST, toasts, dialogs,
//              context menus;
// - `data.js`: loading and refreshing guild data;
// - `views/` : rail, header, board, queue, admin, settings and dialogs.

import { installContextMenuGuard } from './core/contextmenu.js';
import { settingsControlActive, settingsFormDirty } from './core/dom.js';
import { initTooltips } from './core/tooltip.js';
import { initProfileSync } from './core/profile-sync.js';
import { initSound } from './core/sound.js';
import { initTheme } from './core/theme.js';
import { initBoardCardSize } from './core/board-card-size.js';
import { initSingleLineDescriptions } from './core/measure.js';
import { invoke, listen } from './core/ipc.js';
import { initPageRelease, mediaPlaying, pageHoldsWork } from './core/page-release.js';
import { activeGuild, state } from './core/state.js';
import { notify } from './core/toast.js';
import {
  applyBoardChange,
  applyGuilds,
  clearQueueEndTimer,
  guildInfoAge,
  loadAdmin,
  loadGuildInfo,
  loadQueue,
  refreshQueueAutomatically,
  reloadItemsWhenVisible,
} from './data.js';
import { initGuildRemovalNotices } from './views/notices.js';
import { tickQueueClock } from './views/queue.js';
import { renderRail } from './views/rail.js';
import { startRecorderReplays } from './views/recorder-replay.js';
import { initDeviceSettings, openSettings } from './views/settings.js';
import { showSettingsRemoteUpdate } from './views/settings-banner.js';
import { initUpdateNotice } from './views/update-notice.js';
import { initUploadIngestion } from './views/uploads.js';
import { renderView } from './views/view.js';

// Theme before the first paint: the stored preference (dark by default) is a
// local display setting, applied on <html> and kept in step with Windows.
initTheme();
// Board card size before the first render too: the skeleton grid of the first
// load already has the width the slider shows.
initBoardCardSize();

// No WebView menu (reload, print, save as): the board opens its own menus
// on the rail, the media cards and the queue, and fields keep theirs.
installContextMenuGuard();
initSound();
// The 62ch measure is a fallback: a sentence that fits stays on one line.
initSingleLineDescriptions();
// Hover labels: the native title bubble is drawn by the OS, so every title is
// moved to the board's own layer before the first render.
initTooltips();

listen('overlay://guilds', applyGuilds);

// Device settings: changes made elsewhere and the tray's « Paramètres… » view.
initDeviceSettings();
// A ready update only shows a banner when automatic installs are disabled.
initUpdateNotice();
// Each saved replay opens in the montage editor once the board is shown.
startRecorderReplays();

// The device profile follows the linked Discord account: refresh every six
// hours like the server does. Guild loads and a fresh link sync sooner. The
// periodic read must fetch the member again, not replay the cached one; while
// a settings field is being edited, leave the form alone.
initProfileSync({
  refresh: () => {
    if (state.page === 'settings' && (settingsControlActive() || settingsFormDirty())) {
      return false;
    }
    return loadGuildInfo({ quiet: true });
  },
});

// Asynchronous media ingestions: conversion results and board resync.
initUploadIngestion();

// Guilds removed by the shell (deleted, member removed, device revoked).
initGuildRemovalNotices();

// The queue is refreshed on a WebSocket hint instead of polling: the server
// limits each IP to a fixed number of requests per 15 minutes, shared by every
// device behind the same connection.
let queueHintTimer = null;
listen('overlay://queue-hint', (payload) => {
  if (!payload || payload.guildId !== state.activeGuildId) {
    return;
  }
  // The hint already refreshes the queue: the end-of-media refresh scheduled
  // earlier is now redundant.
  clearQueueEndTimer();
  clearTimeout(queueHintTimer);
  // Short coalescing window: the overlay starts the next media immediately, so
  // the board must not stay on the previous card for half a second.
  queueHintTimer = setTimeout(refreshQueueAutomatically, 150);
});

// A media was added, edited or deleted on the active guild's board (by anyone,
// from the board or from Discord): apply just that item, or fall back to the
// coalesced full reload when the hint cannot be trusted on its own.
listen('overlay://board-changed', (payload) => {
  applyBoardChange(payload);
});

// A member, invite, pairing code, ban or audit entry changed on another board
// (or from the Discord side). Reload only what the open admin sub-tab shows,
// coalesced: several mutations produce one read. The server sends one hint per
// mutation; 300 ms is enough to group a role change and its audit entry.
let adminChangedTimer = null;
listen('overlay://admin-changed', (payload) => {
  if (!payload || payload.guildId !== state.activeGuildId) {
    return;
  }
  if (state.page !== 'guild' || state.tab !== 'admin') {
    return;
  }
  clearTimeout(adminChangedTimer);
  adminChangedTimer = setTimeout(() => {
    if (
      state.page === 'guild' &&
      state.tab === 'admin' &&
      state.activeGuildId === payload.guildId
    ) {
      // Force: a reload already in flight may have read the lists before the
      // mutation, so it must not swallow this hint through the request dedupe.
      loadAdmin({ quiet: true, force: true });
    }
  }, 300);
});

// The server changed this overlay's session mode or effective rights: read
// `GET /overlay/guild` again and redraw, without reconnecting the socket.
listen('overlay://rights-changed', (payload) => {
  if (!payload || payload.guildId !== state.activeGuildId) {
    return;
  }
  loadGuildInfo({ quiet: true }).then(() => renderView());
});

// Another board changed the guild's server settings. Reload the cached info;
// while a form is dirty (even if focus moved away), keep it and offer an
// explicit reload, so the user's unsaved values are never thrown away.
function reloadGuildSettings() {
  return loadGuildInfo({ quiet: true, force: true, allowDirty: true });
}

listen('overlay://guild-settings-changed', (payload) => {
  if (!payload || payload.guildId !== state.activeGuildId) {
    return;
  }
  if (
    state.page === 'guild' &&
    state.tab === 'settings' &&
    (settingsControlActive() || settingsFormDirty())
  ) {
    showSettingsRemoteUpdate({ onReload: reloadGuildSettings });
    return;
  }
  loadGuildInfo({ quiet: true, force: true });
});

// Fallback: a slow refresh only while the queue is really visible and
// focused. No other periodic call to loadQueue.
setInterval(() => {
  if (document.hidden) {
    if (state.tab === 'queue') {
      state.queueStale = true;
    }
    return;
  }
  if (state.tab === 'queue' && document.hasFocus()) {
    refreshQueueAutomatically();
  }
}, 30000);

// Focus and visibility share one throttle. While the socket is up, its hints
// already keep the queue current: a slower catch-up read is enough.
const FOCUS_QUEUE_THROTTLE_MS = 15000;
const FOCUS_QUEUE_THROTTLE_CONNECTED_MS = 60000;
// The count of connected overlays also follows the socket's peer updates.
const FOCUS_GUILD_THROTTLE_MS = 60000;

function activeGuildConnected() {
  const guild = activeGuild();
  return Boolean(guild && guild.connection && guild.connection.status === 'connected');
}

let lastFocusQueueLoad = 0;
function loadQueueOnFocus() {
  const now = Date.now();
  if (state.queueStale) {
    if (document.hidden) {
      return;
    }
    // The queue changed while the page was hidden: read it once.
    state.queueStale = false;
    lastFocusQueueLoad = now;
    loadQueue();
    return;
  }
  const throttle = activeGuildConnected() ? FOCUS_QUEUE_THROTTLE_CONNECTED_MS : FOCUS_QUEUE_THROTTLE_MS;
  if (now - lastFocusQueueLoad < throttle) {
    return;
  }
  lastFocusQueueLoad = now;
  refreshQueueAutomatically();
}

// A background read: a failure keeps the last info and shows no toast, or
// every alt-tab would show the same error again.
function loadGuildOnFocus() {
  if (!state.activeGuildId || guildInfoAge() < FOCUS_GUILD_THROTTLE_MS) {
    return;
  }
  loadGuildInfo({ quiet: true });
}

window.addEventListener('focus', () => {
  loadGuildOnFocus();
  loadQueueOnFocus();
  reloadItemsWhenVisible();
});
// 250 ms: the overlay countdown refreshes every 200 ms, so the queue clock must
// not wait a whole second to show the same second as the overlay. The on-air
// bar is also shown on the Board tab, so the tick must not be limited to the
// queue view.
setInterval(() => {
  if (state.page === 'guild' && state.queue.playing && !document.hidden) {
    // Only the clock moves: rebuilding the view here closed the history and
    // dropped keyboard focus on every tick.
    tickQueueClock();
  }
}, 250);
document.addEventListener('visibilitychange', () => {
  if (!document.hidden) {
    loadQueueOnFocus();
    reloadItemsWhenVisible();
  }
});

// A board left closed gives its page back (pictures, memory, GPU textures):
// the shell loads it again when the board is shown.
initPageRelease({
  doc: document,
  holdsWork: () =>
    pageHoldsWork({
      dialogOpen: Boolean(document.getElementById('dialog-root')?.firstElementChild),
      settingsDirty: settingsFormDirty(),
      mediaPlaying: mediaPlaying(document),
      uploads: state.uploads,
    }),
  release: () => invoke('board_release'),
});

// The tray stores the view before the board exists: consume it once.
invoke('board_take_pending_view')
  .then((view) => {
    if (view === 'settings') {
      openSettings();
    }
  })
  .catch(() => {});

invoke('guilds_list')
  .then(applyGuilds)
  .catch((error) => {
    renderView();
    notify(String(error.message || error), true);
  });
renderRail();
renderView();
