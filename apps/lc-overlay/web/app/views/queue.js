// Queue tab and "on air" bar.

import { api } from '../core/api.js';
import { performAction } from '../core/action-ui.js';
import { openContextMenu } from '../core/contextmenu.js';
import { h, icon } from '../core/dom.js';
import { seekStepSeconds } from '../core/device-settings.js';
import { formatDuration, relativeTime } from '../core/format.js';
import { canAddHistoryToBoard, historyStatus } from '../core/history-status.js';
import { historyTile } from '../core/history-thumbnail.js';
import { invoke } from '../core/ipc.js';
import { jobMeta, jobOriginLabel, jobOriginTitle, jobTitle } from '../core/job-format.js';
import { queueClock, resumedPlaying } from '../core/queue-clock.js';
import { seekRatioFromPointer } from '../core/queue-seek.js';
import { requestGuildStop, stopRequest } from '../core/queue-stop.js';
import { moveInQueue, moveToQueue, queueJobIds } from '../core/queue-order.js';
import { can, describeError, state, activeGuild } from '../core/state.js';
import { notify } from '../core/toast.js';
import { confirmDialog } from '../core/ui.js';
import { loadQueue, refreshQueueAutomatically } from '../data.js';
import { renderHeader } from './header.js';
import { renderView } from './view.js';

// Where the job comes from: a board item ("board"), a one-off play / client
// ingest without a board item ("once") or a text sent straight to the queue
// ("direct"). Hidden when the server does not say (older server).
function originBadge(job) {
  const label = jobOriginLabel(job);
  if (!label) {
    return null;
  }
  return h('span', { class: 'badge queue-origin', title: jobOriginTitle(job) || '' }, label);
}

// La carte « en cours » de la file reste éditoriale : une tuile de type et un
// titre, sans horloge ni progression. Le transport vit dans la barre à
// l'antenne, qui est le seul endroit où l'on peut agir sur la lecture.
function nowIcon(job) {
  const kind = job.media?.kind || job.kind;
  return kind === 'video' || kind === 'image' || kind === 'audio' ? kind : 'play';
}

// First line: the resolved title and its origin. Second line: the author
// and/or the media details (`jobMeta`), so a one-off play or an ingest keeps
// its format, size and source in the queue and in the history.
function jobWhat(job, author) {
  const details = [author ? `Ajouté par ${author}` : null, jobMeta(job)].filter(Boolean).join(' · ');
  return h(
    'div',
    { class: 'queue-what' },
    h('div', { class: 'queue-title' }, h('span', { class: 'ellipsis' }, jobTitle(job)), originBadge(job)),
    details ? h('div', { class: 'sub ellipsis' }, details) : null,
  );
}

// Stop actions offered for the playing media. « Ici » only clears this
// device's overlay, so it needs no permission; « pour la guilde » stops the
// guild's playback and requires the `stop` permission.
export function stopActions(canStopForAll) {
  const actions = [
    {
      id: 'local',
      label: 'Arrêter ici',
      title: 'Arrête la lecture sur cet appareil seulement',
      onPress: (control) => stopPlaybackLocally(control),
      onSelect: () => stopPlaybackLocally(),
    },
  ];
  if (canStopForAll) {
    actions.push({
      id: 'all',
      label: 'Arrêter pour la guilde',
      title: 'Arrête la lecture pour tous les overlays de la guilde',
      onPress: (control) => stopPlayback(control),
      onSelect: () => stopPlayback(),
    });
  }
  return actions;
}

function stopButtons() {
  return stopActions(can('stop')).map((action) =>
    h(
      'button',
      {
        class: action.id === 'local' ? 'btn is-quiet' : 'btn is-danger',
        title: action.title,
        onClick: (event) => action.onPress(event.currentTarget),
      },
      icon('stop'),
      action.label,
    ),
  );
}

// Shared pause: the server freezes the guild's playback on every overlay.
// Local cuts keep their own control in the header.
function pauseButton() {
  if (!can('stop')) {
    return null;
  }
  const paused = sharedPaused();
  return h(
    'button',
    {
      class: `btn is-quiet queue-pause${paused ? ' is-active' : ''}`,
      title: paused
        ? 'Reprendre la lecture pour tous les appareils de la guilde'
        : 'Mettre la lecture en pause pour tous les appareils de la guilde',
      'aria-label': paused ? 'Reprendre la lecture pour la guilde' : 'Mettre la lecture en pause pour la guilde',
      onClick: (event) => toggleGuildPause(event.currentTarget, paused),
    },
    icon(paused ? 'play' : 'pause'),
  );
}

// A pause belongs to one job. The queue and the guilds reach the board through
// two separate paths, so the pause on hand may be the one of another job.
function sharedPause() {
  const guild = activeGuild();
  const connection = guild && guild.connection;
  const pausedJobId = connection && connection.pausedJobId;
  const ownJob = !pausedJobId || pausedJobId === playingJobId();
  const paused = Boolean(connection && connection.paused && ownJob);
  return {
    paused,
    remainingMs: paused ? guild.connection.pausedRemainingMs : null,
  };
}

function playingJobId() {
  return state.queue.playing ? state.queue.playing.id : null;
}

function sharedPaused() {
  return sharedPause().paused;
}

// Shared seek: the server moves the playback of every overlay of the guild.
// The buttons are icon-only; their title carries the step chosen on this
// device, and the track jumps to the clicked position.
function seekButton(iconName, title, deltaSec) {
  if (!can('stop')) {
    return null;
  }
  return h(
    'button',
    {
      class: 'btn is-quiet onair-seek',
      title,
      'aria-label': title,
      onClick: (event) => seekGuild(event.currentTarget, { deltaSec }),
    },
    icon(iconName),
  );
}

// Current / total, e.g. "0:12 / 0:30". `formatDuration` returns null at zero,
// so the start of a job still reads 0:00.
function onAirTimeText(clock) {
  const total = Math.max(0, Math.round(clock.duration));
  const elapsed = Math.min(total, Math.max(0, Math.round(clock.elapsed)));
  return `${formatDuration(elapsed) || '0:00'} / ${formatDuration(total) || '0:00'}`;
}

// The seek track is rebuilt with the bar on every guilds/queue refresh. Reading
// the fill's computed scale before that rebuild keeps the visible position: a
// fresh fill restarted at the server ratio would otherwise look like a jump.
function onAirVisualRatio() {
  const fill = document.querySelector('[data-onair-progress]');
  if (!fill) {
    return null;
  }
  const transform = getComputedStyle(fill).transform;
  const match = /^matrix\(([^,]+)/.exec(transform);
  if (!match) {
    return null;
  }
  const value = Number(match[1]);
  return Number.isFinite(value) ? Math.max(0, Math.min(1, value)) : null;
}

function seekBar(playing, visualRatio = null) {
  if (!can('stop')) {
    return null;
  }
  const clock = queueClock(playing, Date.now(), sharedPause());
  const { backSec, forwardSec } = seekStepSeconds();
  const initialRatio = Number.isFinite(visualRatio) ? visualRatio : clock.ratio;
  const fill = h('span', {
    class: 'onair-seekbar-fill',
    'data-onair-progress': '',
    style: `transform:scaleX(${initialRatio})`,
  });
  // Start from the ratio that was on screen, then join the live clock on the
  // next frame. Starting the new node at `clock.ratio` would show a jump, but
  // freezing it at `initialRatio` would strand the bar when no tick follows
  // (a pause freezes the clock): the transition absorbs the small difference.
  if (Number.isFinite(visualRatio) && Math.abs(initialRatio - clock.ratio) > 0.002) {
    requestAnimationFrame(() => {
      if (fill.isConnected) {
        fill.style.transform = `scaleX(${clock.ratio})`;
      }
    });
  }
  return h(
    'div',
    {
      class: 'onair-seekbar',
      role: 'slider',
      tabindex: '0',
      'aria-label': 'Position de lecture partagée',
      'aria-valuemin': '0',
      'aria-valuemax': String(Math.max(0, Math.round(clock.duration))),
      'aria-valuenow': String(Math.max(0, Math.round(clock.elapsed))),
      onPointerDown: (event) => {
        if (event.button !== 0) {
          return;
        }
        event.preventDefault();
        const slider = event.currentTarget;
        const fill = slider.querySelector('[data-onair-progress]');
        onAirDragging = true;
        if (fill) {
          fill.classList.add('is-instant');
        }
        const update = (clientX) => {
          const ratio = seekRatioFromPointer(clientX, slider.getBoundingClientRect());
          if (fill) {
            fill.style.transform = `scaleX(${ratio})`;
          }
          slider.setAttribute(
            'aria-valuenow',
            String(Math.round(ratio * Math.max(0, clock.duration))),
          );
          return ratio;
        };
        const finish = (finishEvent) => {
          slider.removeEventListener('pointermove', move);
          slider.removeEventListener('pointerup', finish);
          slider.removeEventListener('pointercancel', finish);
          onAirDragging = false;
          if (fill) {
            fill.classList.remove('is-instant');
          }
          if (finishEvent.type === 'pointercancel') {
            tickQueueClock();
            return;
          }
          const ratio = seekRatioFromPointer(finishEvent.clientX, slider.getBoundingClientRect());
          seekGuild(null, { positionRatio: ratio });
        };
        const move = (moveEvent) => update(moveEvent.clientX);
        try {
          slider.setPointerCapture?.(event.pointerId);
        } catch {
          // Synthetic pointer events (tests, automation) have no active pointer.
        }
        slider.addEventListener('pointermove', move);
        slider.addEventListener('pointerup', finish);
        slider.addEventListener('pointercancel', finish);
        update(event.clientX);
      },
      onKeyDown: (event) => {
        if (event.key === 'ArrowLeft') {
          event.preventDefault();
          seekGuild(null, { deltaSec: -backSec });
        } else if (event.key === 'ArrowRight') {
          event.preventDefault();
          seekGuild(null, { deltaSec: forwardSec });
        } else if (event.key === 'Home') {
          event.preventDefault();
          seekGuild(null, { positionRatio: 0 });
        } else if (event.key === 'End') {
          event.preventDefault();
          seekGuild(null, { positionRatio: 1 });
        }
      },
    },
    fill,
  );
}

async function seekGuild(control, target) {
  await performAction(control, 'queue-seek', async () => {
    const response = await invoke('media_board_seek', {
      payload: { guildId: state.activeGuildId, ...target },
    });
    if (response && !response.ok) {
      throw new Error(describeError(response.reason));
    }
    // The seek changed `startedAt` server-side (and froze a new remaining time
    // while paused): a fresh read supersedes the in-flight queue snapshot.
    await loadQueue({ fresh: true, quiet: true });
    renderOnAir();
  });
}

// The guild is cut on this device: no media is received, so neither the
// on-air bar nor the queue is shown (their stop controls would fail).
function locallyCut() {
  const guild = activeGuild();
  return Boolean(guild && guild.membership && guild.membership.muted);
}

async function toggleGuildPause(control, paused) {
  await performAction(control, 'queue-pause', async () => {
    const response = await invoke('media_board_pause', {
      payload: { guildId: state.activeGuildId, paused: !paused },
    });
    if (response && !response.ok) {
      throw new Error(describeError(response.reason));
    }
    renderOnAir();
  });
}

function openStopMenu(event) {
  openContextMenu(
    event,
    stopActions(can('stop')).map((action) => ({ label: action.label, icon: 'stop', onSelect: action.onSelect })),
  );
}

function openPendingMenu(event, job) {
  // Without the moderation permission there is no action, so no menu.
  if (!can('moderateQueue')) {
    openContextMenu(event, []);
    return;
  }
  const index = state.queue.pending.findIndex((entry) => entry.id === job.id);
  const last = state.queue.pending.length - 1;
  openContextMenu(event, [
    { heading: jobTitle(job) },
    index > 0 ? { label: 'Monter', icon: 'up', onSelect: () => moveJob(job, -1) } : null,
    index >= 0 && index < last ? { label: 'Descendre', icon: 'down', onSelect: () => moveJob(job, 1) } : null,
    'separator',
    { label: 'Retirer', icon: 'close', onSelect: () => removeJob(job) },
    'separator',
    { label: 'Vider…', icon: 'remove', danger: true, onSelect: () => clearQueue() },
  ].filter(Boolean));
}

// The on-air bar is reused (only its children are replaced): bind its menu once.
let onAirMenuBound = false;

// The history is a <details> rebuilt on every queue render: remember whether the
// user opened it (and for which guild) so a refresh does not close it.
let historyOpenGuildId = null;
let historyOpen = false;

// Drag-and-drop of a pending row: the source id and the row currently under
// the pointer. Classes are toggled in place so a re-render never cancels the
// native drag; the queue is only re-rendered once the drop is accepted.
let draggedQueueJobId = null;
let overQueueJobId = null;

// A resume shifts `startedAt` server-side by the paused time. The board anchors
// a local copy at the frozen position and restarts the animation at once; the
// fresh read then replaces it with the server's exact anchor. Without that
// local anchor the bar would stay still for the read latency and jump when the
// read lands.
let pausedElapsed = null;
let resumeReloadPending = false;
let pauseGuildId = null;
let pauseJobId = null;
let lastPaused = null;
let lastPausedRemaining = null;
let onAirDragging = false;
// The job the visible on-air bar was painted for, null while the bar is hidden.
let onAirJobId = null;
let lastPendingCount = 0;
let pendingWidth = 0;
// Kept across renders: replacing this node on every queue/guilds update would
// cancel the entrance transition and make the seek track jump instead.
const pendingSlot = h('span', { class: 'onair-pending-slot', 'aria-hidden': 'true' }, [
  h('span', { class: 'meta onair-pending' }),
]);
const pendingText = pendingSlot.firstElementChild;

function pausedClockElapsed(pause) {
  const playing = state.queue.playing;
  return playing ? queueClock(playing, Date.now(), pause).elapsed : null;
}

function resumeQueueAnimation(frozenElapsed) {
  const playing = state.queue.playing;
  if (!playing) {
    return false;
  }
  const now = Date.now();
  const resumed = resumedPlaying(playing, frozenElapsed, now);
  state.queue.playing = resumed;
  return true;
}

function syncQueuePause() {
  const pause = sharedPause();
  const guildId = state.activeGuildId;
  const jobId = playingJobId();
  if (guildId !== pauseGuildId || jobId !== pauseJobId) {
    // Another guild or another job is not a resume: the frozen position belongs
    // to the previous media. A queue read brings the data of the new one.
    pauseGuildId = guildId;
    pauseJobId = jobId;
    lastPaused = pause.paused;
    lastPausedRemaining = pause.paused ? pause.remainingMs ?? null : null;
    resumeReloadPending = false;
    pausedElapsed = pause.paused ? pausedClockElapsed(pause) : null;
    if (pause.paused) {
      tickQueueClock();
    }
    return;
  }
  if (pause.paused === lastPaused) {
    if (pause.paused) {
      // A shared seek keeps the pause but moves its frozen remaining time. The
      // board learns it through the guilds update: follow it instead of keeping
      // the position from before the seek.
      if (pause.remainingMs != null && pause.remainingMs !== lastPausedRemaining) {
        lastPausedRemaining = pause.remainingMs;
        pausedElapsed = pausedClockElapsed(pause);
        tickQueueClock();
      } else if (pausedElapsed == null) {
        pausedElapsed = pausedClockElapsed(pause);
      }
    }
    return;
  }
  lastPaused = pause.paused;
  if (pause.paused) {
    lastPausedRemaining = pause.remainingMs ?? null;
    pausedElapsed = pausedClockElapsed(pause);
    // Freeze at once rather than waiting for the next tick: the CSS animation
    // would otherwise keep advancing for up to a quarter of a second.
    tickQueueClock();
    return;
  }
  lastPausedRemaining = null;
  const frozen = pausedElapsed;
  pausedElapsed = null;
  // Restart from the frozen position immediately: waiting for the fresh read
  // would hold the bar still and then move it forward by the read latency.
  const resumed = frozen != null && resumeQueueAnimation(frozen);
  resumeReloadPending = !resumed;
  const reloaded = () => {
    resumeReloadPending = false;
    tickQueueClock();
  };
  // Reconcile with the server's exact anchor in the background: repainting the
  // queue here would reset the running CSS animation and make the bar jump. If
  // there was no frozen position to resume from, the read has to render.
  loadQueue({ fresh: true, quiet: true, render: !resumed }).then(reloaded, reloaded);
}

// Fast tick (250 ms): update only the shared on-air clock and seek track. A
// full `renderView()` here would close an open history and drop keyboard focus.
export function tickQueueClock(now = Date.now()) {
  if (resumeReloadPending) {
    return;
  }
  const playing = state.queue.playing;
  if (!playing) {
    return;
  }
  // The job changed since the bar was painted: the fill on screen still belongs
  // to the previous media, so it must be replaced, not slid back to the start.
  if (onAirJobId !== null && playing.id !== onAirJobId) {
    renderOnAir();
  }
  const pause = sharedPause();
  const clock = queueClock(playing, now, pause);
  const onAirTime = document.querySelector('[data-onair-time]');
  if (onAirTime) {
    onAirTime.textContent = onAirTimeText(clock);
  }
  // The on-air seek track is a static fill (no compositor animation): follow
  // the same clock here so the shared position stays readable while it plays.
  const onAirFill = document.querySelector('[data-onair-progress]');
  if (onAirFill) {
    // Keep the 250 ms interpolation while pausing: snapping the fill to the
    // server's frozen ratio would be the jump this bar is trying to avoid.
    if (!onAirDragging) {
      onAirFill.style.transform = `scaleX(${clock.ratio})`;
    }
  }
  const onAirSlider = document.querySelector('.onair-seekbar');
  if (onAirSlider && !onAirDragging) {
    onAirSlider.setAttribute('aria-valuenow', String(Math.max(0, Math.round(clock.elapsed))));
  }
}

function bindOnAirMenu() {
  if (onAirMenuBound) {
    return;
  }
  const bar = document.getElementById('onair');
  if (!bar) {
    return;
  }
  bar.addEventListener('contextmenu', openStopMenu);
  onAirMenuBound = true;
}

function queueSkeleton() {
  return h(
    'div',
    { class: 'list queue-skeleton', role: 'status', 'aria-busy': 'true' },
    h('span', { class: 'sr-only' }, 'Chargement de la file…'),
    Array.from({ length: 3 }, () =>
      h('div', { class: 'line is-queue is-skeleton' }, h('span', { class: 'skeleton-block' })),
    ),
  );
}

function retryQueue() {
  if (!state.queueError) {
    return;
  }
  state.queueLoaded = false;
  state.queueError = null;
  renderView();
  loadQueue();
}

function clearQueueDropMarkers() {
  for (const element of document.querySelectorAll('.line.is-queue.is-drop-target')) {
    element.classList.remove('is-drop-target');
  }
  for (const element of document.querySelectorAll('.line.is-queue.is-dragging')) {
    element.classList.remove('is-dragging');
  }
  overQueueJobId = null;
}

async function movePendingTo(fromId, targetId) {
  const before = state.queue.pending.slice();
  const after = moveToQueue(before, fromId, targetId);
  if (after.every((entry, index) => entry.id === before[index].id)) {
    return;
  }
  const jobIds = queueJobIds(after);
  state.queue.pending = after;
  paintQueue();
  await performAction(null, `queue-reorder:${fromId}:${targetId}`, () => api('POST', '/overlay/queue/reorder', { jobIds }), {
    rollback: () => {
      state.queue.pending = before;
      paintQueue();
    },
    onError: () => loadQueue(),
    onSuccess: () => loadQueue(),
  });
}

async function dropPendingOn(target) {
  const fromId = draggedQueueJobId;
  draggedQueueJobId = null;
  clearQueueDropMarkers();
  if (!fromId || fromId === target.id) {
    return;
  }
  await movePendingTo(fromId, target.id);
}

export function renderQueue() {
  const { playing, pending } = state.queue;
  // A guild cut on this device receives nothing: hide its queue instead of
  // offering stop controls that cannot reach a closed session.
  if (locallyCut()) {
    return h(
      'div',
      { class: 'empty' },
      h('h2', null, 'Guilde coupée ici'),
      h(
        'p',
        null,
        'Cet appareil ne reçoit plus les médias de cette guilde. Utilisez « Réactiver ici » dans l’en-tête pour les revoir.',
      ),
    );
  }
  // Before the first read, a queue is not empty: it is unknown.
  if (!state.queueLoaded && !state.queueError) {
    return h('div', null, queueSkeleton(), renderHistory());
  }
  const blocks = [];
  if (playing) {
    const title = jobTitle(playing);
    blocks.push(
      h(
        'div',
        { class: 'now now-compact', onContextMenu: openStopMenu },
        h('span', { class: 'now-art', 'aria-hidden': 'true' }, icon(nowIcon(playing))),
        h(
          'div',
          { class: 'now-copy' },
          h('strong', { class: 'now-title', title }, title),
          h(
            'div',
            { class: 'row now-meta' },
            originBadge(playing),
            playing.authorName ? h('span', { class: 'meta now-author' }, `par ${playing.authorName}`) : null,
          ),
        ),
        h('span', { class: 'badge now-live' }, 'En cours'),
      ),
    );
  }
  if (state.queueError && !playing && pending.length === 0) {
    blocks.push(
      h(
        'div',
        { class: 'empty' },
        h('h2', null, 'File indisponible'),
        h('p', null, state.queueError),
        h('button', { class: 'btn is-primary', onClick: retryQueue }, 'Réessayer'),
      ),
    );
  } else if (pending.length === 0) {
    blocks.push(
      h(
        'div',
        { class: 'empty' },
        h('h2', null, playing ? 'Rien d’autre en attente' : 'La file est vide'),
      ),
    );
  } else {
    const total = pending.reduce((sum, job) => sum + (job.durationSec || 0), 0);
    blocks.push(
      h(
        'div',
        { class: 'list' },
        pending.map((job, index) =>
          h(
            'div',
            {
              class: 'line is-queue',
              draggable: can('moderateQueue'),
              onContextMenu: (event) => openPendingMenu(event, job),
              onDragStart: (event) => {
                if (!can('moderateQueue') || !event.dataTransfer) {
                  return;
                }
                draggedQueueJobId = job.id;
                // Fond appliqué tout de suite pour que l'image glissée soit opaque.
                const line = event.currentTarget;
                line.classList.add('is-dragging');
                void line.offsetWidth;
                event.dataTransfer.effectAllowed = 'move';
                event.dataTransfer.setData('text/plain', job.id);
                event.dataTransfer.setDragImage(line, 16, 16);
              },
              onDragEnd: () => {
                draggedQueueJobId = null;
                clearQueueDropMarkers();
              },
              onDragOver: (event) => {
                if (!draggedQueueJobId || draggedQueueJobId === job.id) {
                  return;
                }
                event.preventDefault();
                if (event.dataTransfer) {
                  event.dataTransfer.dropEffect = 'move';
                }
                if (overQueueJobId !== job.id) {
                  for (const element of document.querySelectorAll('.line.is-queue.is-drop-target')) {
                    element.classList.remove('is-drop-target');
                  }
                  event.currentTarget.classList.add('is-drop-target');
                  overQueueJobId = job.id;
                }
              },
              onDragLeave: (event) => {
                if (overQueueJobId === job.id && !event.currentTarget.contains(event.relatedTarget)) {
                  event.currentTarget.classList.remove('is-drop-target');
                  overQueueJobId = null;
                }
              },
              onDrop: (event) => {
                event.preventDefault();
                void dropPendingOn(job);
              },
            },
            h(
              'span',
              { class: 'queue-grip-wrap' },
              can('moderateQueue')
                ? h(
                    'button',
                    {
                      class: 'queue-grip',
                      type: 'button',
                      title: 'Glisser pour réordonner',
                      'aria-label': `Réordonner ${jobTitle(job)}`,
                      onKeyDown: (event) => {
                        if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
                          event.preventDefault();
                          void moveJob(job, event.key === 'ArrowUp' ? -1 : 1, event.currentTarget);
                        }
                      },
                    },
                    icon('menu'),
                  )
                : null,
              h('span', { class: 'meta' }, index + 1),
            ),
            jobWhat(job, job.authorName),
            h('span', { class: 'meta' }, formatDuration(job.durationSec) || ''),
            can('moderateQueue')
              ? h(
                  'span',
                  { class: 'queue-row-actions' },
                  h(
                    'button',
                    {
                      class: 'btn is-quiet icon-btn',
                      'aria-label': `Monter ${jobTitle(job)} dans la file`,
                      title: 'Monter',
                      disabled: index === 0,
                      onClick: (event) => moveJob(job, -1, event.currentTarget),
                    },
                    icon('up'),
                  ),
                  h(
                    'button',
                    {
                      class: 'btn is-quiet icon-btn',
                      'aria-label': `Descendre ${jobTitle(job)} dans la file`,
                      title: 'Descendre',
                      disabled: index === pending.length - 1,
                      onClick: (event) => moveJob(job, 1, event.currentTarget),
                    },
                    icon('down'),
                  ),
                  h(
                    'button',
                    {
                      class: 'btn is-quiet icon-btn',
                      'aria-label': `Retirer ${jobTitle(job)} de la file`,
                      title: 'Retirer',
                      onClick: (event) => removeJob(job, event.currentTarget),
                    },
                    icon('close'),
                  ),
                )
              : h('span'),
          ),
        ),
      ),
      h(
        'div',
        { class: 'row is-wrap queue-foot' },
        // Pending jobs often have no duration yet (it is fixed when playback starts).
        h(
          'span',
          { class: 'meta' },
          formatDuration(total)
            ? `${pending.length} média${pending.length > 1 ? 's' : ''} en attente · ${formatDuration(total)} au total`
            : `${pending.length} média${pending.length > 1 ? 's' : ''} en attente`,
        ),
        h('span', { class: 'spacer' }),
        can('moderateQueue') ? h('button', { class: 'btn is-danger', onClick: clearQueue }, 'Vider…') : null,
      ),
    );
  }
  if (state.queueError && (playing || pending.length > 0)) {
    blocks.push(
      h(
        'div',
        { class: 'board-banner is-stale', role: 'status' },
        h('span', null, 'Impossible d’actualiser la file.'),
        h('button', { class: 'btn is-quiet', onClick: retryQueue }, 'Réessayer'),
      ),
    );
  }
  return h('div', null, blocks, renderHistory());
}

// Picture of the media a history row played, so two plays are told apart at a
// glance. The glyph of the media kind is always there: it shows while the
// picture loads, and stays when there is none or when it fails to load (signed
// URL expired, file gone from the server's cache).
function historyThumb(job) {
  const tile = historyTile(job);
  return h(
    'span',
    { class: 'history-thumb', 'aria-hidden': 'true' },
    icon(tile.icon),
    tile.url
      ? h('img', {
          src: tile.url,
          alt: '',
          loading: 'lazy',
          decoding: 'async',
          draggable: 'false',
          onLoad: (event) => event.currentTarget.parentElement?.classList.add('has-picture'),
          onError: (event) => event.currentTarget.remove(),
        })
      : null,
  );
}

// Last finished/failed plays of the guild, collapsed by default. A job a
// moderator removed from the queue is `FAILED` in the database but carries
// `removedAt`: `historyStatus` keeps it apart from a real playback failure.
function renderHistory() {
  if (!can('viewQueue') || state.queueHistory.length === 0) {
    return null;
  }
  if (state.activeGuildId !== historyOpenGuildId) {
    historyOpenGuildId = state.activeGuildId;
    historyOpen = false;
  }
  const items = state.queueHistory.slice(0, 30);
  const rows = items.map((job) => {
    const status = historyStatus(job);
    return h(
      'div',
      { class: 'line is-history' },
      h('span', { class: `history-status ${status.className}`, title: status.title, 'aria-label': status.title }, icon(status.icon)),
      historyThumb(job),
      jobWhat(job, null),
      h('span', { class: 'sub ellipsis' }, job.authorName ? `par ${job.authorName}` : '—'),
      h('span', { class: 'sub', title: job.finishedAt || '' }, relativeTime(job.finishedAt)),
      // Always a cell, so the grid keeps its columns on rows without a button.
      canAddHistoryToBoard(job, can('addMedia'))
        ? h(
            'button',
            {
              class: 'btn is-quiet icon-btn',
              'aria-label': `Ajouter ${jobTitle(job)} au board`,
              title: 'Ajouter au board',
              onClick: (event) => addHistoryToBoard(job, event.currentTarget),
            },
            icon('plus'),
          )
        : h('span'),
    );
  });
  return h(
    'details',
    {
      class: 'queue-history',
      open: historyOpen,
      onToggle: (event) => {
        if (event.target === event.currentTarget) {
          historyOpen = event.currentTarget.open;
        }
      },
    },
    h('summary', null, `Historique (${items.length})`),
    h('div', { class: 'list' }, rows),
  );
}

// Adds a played-once media to the board. The server reuses the job's stored
// media (no download); the board itself is refreshed by `board.changed`, and
// the history is re-read so the row turns into a « Board » one.
async function addHistoryToBoard(job, control) {
  await performAction(control, `history-board:${job.id}`, () => api('POST', `/overlay/queue/${encodeURIComponent(job.id)}/board`), {
    success: (result) => (result && result.added === false ? 'Ce média est déjà sur le board.' : 'Média ajouté au board.'),
    onSuccess: () => loadQueue({ fresh: true, quiet: true }),
    // The media may have left the server's cache since the history was read.
    onError: (error) => {
      notify(error.message, true);
      return loadQueue({ fresh: true, quiet: true });
    },
  });
}

export async function stopPlayback(control) {
  // The stop names the media this board shows as playing: if the guild already
  // moved on to the next one, the server stops nothing for the others.
  const guildId = state.activeGuildId;
  const playing = state.queue.playing;
  if (!stopRequest(guildId, playing)) {
    notify('Aucun média en cours pour cette guilde.');
    return;
  }
  await performAction(control, 'queue-stop', async () => {
    const response = await requestGuildStop(guildId, playing, invoke);
    if (response && !response.ok) {
      throw new Error(describeError(response.reason));
    }
    setTimeout(refreshQueueAutomatically, 400);
  });
}

// Stops the media on this device only: the guild keeps playing it, so the
// queue is left as it is.
export async function stopPlaybackLocally(control) {
  await performAction(control, 'queue-stop-local', async () => {
    const response = await invoke('media_board_stop_local');
    if (!response) {
      return;
    }
    if (response.ok) {
      notify('Média arrêté sur cet appareil.');
    } else if (response.reason === 'nothing_playing') {
      notify('Aucun média à l’écran sur cet appareil.');
    } else {
      throw new Error(describeError(response.reason));
    }
  });
}

function paintQueue() {
  renderHeader();
  renderOnAir();
  renderView();
}

// Moves a pending media one step and sends the whole order: the server refuses
// a list that no longer matches its queue (another device reordered, removed or
// started a job meanwhile), so the optimistic move is rolled back and the queue
// is reloaded from the server.
export async function moveJob(job, delta, control) {
  const before = state.queue.pending.slice();
  const after = moveInQueue(before, job.id, delta);
  if (after.every((entry, index) => entry.id === before[index].id)) {
    return;
  }
  const jobIds = queueJobIds(after);
  state.queue.pending = after;
  paintQueue();
  await performAction(control, `queue-move:${job.id}:${delta}`, () => api('POST', '/overlay/queue/reorder', { jobIds }), {
    rollback: () => {
      state.queue.pending = before;
      paintQueue();
    },
    onError: () => loadQueue(),
    onSuccess: () => loadQueue(),
  });
}

export async function removeJob(job, control) {
  const index = state.queue.pending.findIndex((entry) => entry.id === job.id);
  const removed = index >= 0 ? state.queue.pending[index] : null;
  await performAction(control, `queue-remove:${job.id}`, () => api('DELETE', `/overlay/queue/${encodeURIComponent(job.id)}`), {
    // The row leaves at once; a refusal puts it back at its place.
    optimistic: () => {
      if (!removed) {
        return;
      }
      const at = state.queue.pending.findIndex((entry) => entry.id === job.id);
      if (at >= 0) {
        state.queue.pending.splice(at, 1);
        paintQueue();
      }
    },
    rollback: () => {
      if (!removed || state.queue.pending.some((entry) => entry.id === job.id)) {
        return;
      }
      state.queue.pending.splice(Math.min(index, state.queue.pending.length), 0, removed);
      paintQueue();
    },
    onSuccess: () => loadQueue(),
  });
}

export async function clearQueue() {
  const count = state.queue.pending.length;
  if (count === 0) {
    return;
  }
  const plural = count > 1;
  confirmDialog(
    'Vider la file d’attente ?',
    `Les ${count} média${plural ? 's' : ''} en attente ser${plural ? 'ont' : 'a'} retiré${plural ? 's' : ''}. Le média à l’antenne n’est pas concerné.`,
    'Vider',
    async () => {
      await performAction(null, 'queue-clear', () => api('DELETE', '/overlay/queue'), {
        success: 'File vidée.',
        onSuccess: () => loadQueue(),
      });
    },
  );
}

export function renderOnAir() {
  bindOnAirMenu();
  const bar = document.getElementById('onair');
  const playing = state.queue.playing;
  if (!playing || !state.activeGuildId || locallyCut()) {
    bar.hidden = true;
    onAirJobId = null;
    lastPendingCount = 0;
    return;
  }
  bar.hidden = false;
  const pause = sharedPause();
  const paused = pause.paused;
  const clock = queueClock(playing, Date.now(), pause);
  // Keep the currently visible position across the rebuild: pausing, resuming
  // or reopening the queue tab must not snap the fill back to the server ratio.
  // Only for the same job: the fill left by the previous media ended at 100 %,
  // and a new media must appear at its own position.
  const visualRatio = playing.id === onAirJobId ? onAirVisualRatio() : null;
  onAirJobId = playing.id;
  const { backSec, forwardSec } = seekStepSeconds();
  // Do not reserve the pending slot when the queue is empty: the seek track
  // takes the whole width. When the first media arrives, the slot expands and
  // the track shrinks with it instead of jumping.
  const pendingCount = state.queue.pending.length;
  const pendingLabel = `${pendingCount} média${pendingCount > 1 ? 's' : ''} en attente`;
  const animatePending = lastPendingCount === 0 && pendingCount > 0;
  lastPendingCount = pendingCount;
  pendingText.textContent = pendingCount ? pendingLabel : '';
  if (pendingCount) {
    pendingText.title = pendingLabel;
    pendingSlot.removeAttribute('aria-hidden');
  } else {
    pendingText.removeAttribute('title');
    pendingSlot.setAttribute('aria-hidden', 'true');
  }
  if (animatePending) {
    // Measure at `auto` before the first paint, then start from zero: the
    // stylesheet may not be applied yet on the first queue render, and a
    // detached/zero-width slot would measure 0.
    pendingSlot.style.transition = 'none';
    pendingSlot.style.width = 'auto';
    pendingSlot.classList.remove('is-visible');
  } else if (pendingCount === 0) {
    pendingSlot.classList.remove('is-visible');
    pendingSlot.style.transition = 'none';
    pendingSlot.style.width = '0px';
    pendingWidth = 0;
  }
  const layout = h('div', { class: 'onair-layout' }, [
    h('div', { class: 'onair-main' }, [
      h('div', { class: 'onair-row onair-row-top' }, [
        h('span', { class: 'pulse' }),
        h('span', { class: 'title ellipsis', title: jobTitle(playing) }, jobTitle(playing)),
        paused ? h('span', { class: 'badge is-off' }, 'En pause') : null,
        playing.authorName ? h('span', { class: 'meta onair-author' }, `par ${playing.authorName}`) : null,
      ]),
      h('div', { class: 'onair-row onair-row-bottom' }, [
        h(
          'span',
          { class: 'onair-time', 'data-onair-time': '', title: 'Temps actuel / temps total' },
          onAirTimeText(clock),
        ),
        seekButton('seek-back', `Reculer de ${backSec} secondes pour tous les appareils`, -backSec),
        pauseButton(),
        seekButton('seek-forward', `Avancer de ${forwardSec} secondes pour tous les appareils`, forwardSec),
        seekBar(playing, visualRatio),
      ]),
    ]),
    h('div', { class: 'onair-side' }, [pendingSlot, ...stopButtons()]),
  ]);
  bar.replaceChildren(layout);
  if (pendingCount > 0) {
    if (animatePending) {
      // The slot was inserted at `auto`: measure that natural width now,
      // before any paint, then restart from zero for the entrance transition.
      // Measuring the text alone would return 0 while the slot is still
      // collapsed on the first render.
      const target = Math.ceil(pendingSlot.getBoundingClientRect().width);
      pendingSlot.style.transition = 'none';
      pendingSlot.style.width = '0px';
      void pendingSlot.offsetWidth;
      // No requestAnimationFrame here: a background board tab throttles it,
      // leaving the counter collapsed for a second. The forced reflow above
      // already gives the transition its 0px start value.
      pendingSlot.style.transition = '';
      pendingSlot.style.width = `${target}px`;
      pendingSlot.classList.add('is-visible');
      pendingWidth = target;
    } else {
      // The slot must be attached to measure its text at its natural width.
      // `max-width` would reach the final width after only a fraction of the
      // transition and the shrink would look almost instant.
      const target = Math.ceil(pendingText.getBoundingClientRect().width);
      if (target !== pendingWidth) {
        pendingSlot.style.transition = '';
        pendingSlot.style.width = `${target}px`;
      }
      pendingWidth = target;
    }
  } else {
    pendingSlot.style.transition = '';
  }
}

document.addEventListener('livechat:device-settings-updated', () => {
  // Seek steps are device settings: relabel the buttons as soon as the view
  // arrives, without waiting for a queue or guilds event.
  renderOnAir();
});

document.addEventListener('livechat:guilds-updated', () => {
  // Reconcile the pause/resume anchor before painting the bar: on resume the
  // server's startedAt is shifted but the local copy is not yet, and painting
  // first would make the fill leap forward by the whole paused duration.
  syncQueuePause();
  renderOnAir();
});

document.addEventListener('livechat:queue', () => {
  // The queue was read again: a job that just changed may have its own pause.
  // The read paints the bar when the job changed.
  syncQueuePause();
});

document.addEventListener('livechat:guild-mute-changed', () => {
  renderOnAir();
  if (state.page === 'guild' && state.tab === 'queue') {
    renderView();
  }
});
