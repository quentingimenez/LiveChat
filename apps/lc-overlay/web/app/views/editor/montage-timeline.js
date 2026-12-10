// Timeline of the audio/video editor: lanes, clips and the gestures that edit
// them. It never touches the preview or the side panel, and it never moves the
// playhead itself: a scrub asks `onSeek`, and the playback controller
// (`montage-playback.js`) answers with `setPlayhead`. Model changes are
// reported through `onChange`, a clip picked by the user through `onSelect`;
// a lane volume, solo or mute also through `onGainChange`, as soon as it moves,
// so the mixed preview follows the slider live.
//
// Each lane can carry a name ("Micro", "Discord"): files opened together
// (`initialFiles`) each get their own named lane, at 0 s. A clip shows the
// waveform of its source once the mixed preview decoded it
// (`setSourcePeaks`).
//
// The ruler and the waveforms are canvases painted with the `--tl-*` tokens of
// the active theme; a theme switch repaints them.
//
// The placement rules and `buildComposePayload` live in `montage-model.js`.

import { apiForGuild } from '../../core/api.js';
import { h, icon, registerIcons } from '../../core/dom.js';
import { state } from '../../core/state.js';
import { subscribeTheme } from '../../core/theme.js';
import { notify } from '../../core/toast.js';
import { startFileUpload } from '../uploads.js';
import {
  addClip,
  addSource,
  addTrack,
  buildComposePayload,
  canPlace,
  clipDuration,
  clipEnd,
  clipMontageMuted,
  createMontage,
  findClip,
  findSource,
  findTrack,
  isWholeSourceClip,
  laneGain,
  MAX_CLIPS,
  MAX_LAYERS,
  MAX_SOURCES,
  MAX_VOLUME,
  MONTAGE_FILE_EXTENSIONS,
  montageFileKind,
  moveClip,
  placeFileLanes,
  projectDuration,
  removeClip,
  setClipEdit,
  setTrackSolo,
  setTrackVolume,
  sourceFromItem,
  splitAt,
  swapClips,
  trackClips,
  trackId,
  trimClip,
} from './montage-model.js';
import { clipWaveBars } from './montage-wave.js';

registerIcons({
  film: 'M4 5h16v14H4zM4 9h16M4 15h16M8 5v14M16 5v14',
  music: 'M9 18V6l10-2v12M9 18a3 3 0 11-6 0 3 3 0 016 0zM19 16a3 3 0 11-6 0 3 3 0 016 0z',
  split: 'M12 3v6M12 15v6M5 12h14M8 7l4 5-4 5M16 7l-4 5 4 5',
  trash: 'M4 7h16M9 7V4h6v3M7 7l1 13h8l1-13',
  plus: 'M12 5v14M5 12h14',
  eye: 'M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12zM12 9a3 3 0 100 6 3 3 0 000-6z',
  'eye-off': 'M3 3l18 18M10.6 6.1A10.9 10.9 0 0112 6c6.4 0 10 6 10 6a18.6 18.6 0 01-3.1 3.8M6.2 6.7A18.4 18.4 0 002 12s3.6 6 10 6a11 11 0 004.1-.8M9.9 9.9a3 3 0 004.2 4.2',
});

// The widest zoom, unless the whole project needs a wider one to fit the
// visible width (`minPxPerSec`).
const MIN_PX_PER_SEC = 8;
const MAX_PX_PER_SEC = 320;
const BASE_PX_PER_SEC = 42;
// Room left after the end of a project shown whole.
const FIT_MARGIN_PX = 24;
// Room after the end of a project wider than the visible width.
const END_ROOM_PX = 240;
const SNAP_PX = 7;
// A waveform canvas is never wider than this: a long clip at a high zoom
// would pass the browser's canvas limit. The canvas is stretched instead.
const MAX_WAVE_PX = 4096;
const WAVE_HEIGHT = 30;
// The ruler is as tall as the title row of the lane labels (montage.css), so
// each lane sits level with its label.
const RULER_HEIGHT = 34;
// Its labels end 4 px above the large ticks, below the playhead's handle.
const RULER_LABEL_TOP = RULER_HEIGHT - 21;
// The ruler's ticks are its label colour, faded.
const MAJOR_TICK_ALPHA = 0.4;
const MINOR_TICK_ALPHA = 0.2;
const TRACK_ORDER = ['video', 'audio'];
const SOURCE_MIME = 'application/x-montage-source';
// The file picker lists the server's own extensions, not the browser's MIME
// types: a .mkv or a .flac is often typed as `application/octet-stream`.
const ACCEPTED_EXTENSIONS = [...MONTAGE_FILE_EXTENSIONS.video, ...MONTAGE_FILE_EXTENSIONS.audio]
  .map((extension) => `.${extension}`)
  .join(',');

function pad(value) {
  return String(value).padStart(2, '0');
}

function formatClock(seconds) {
  const total = Math.max(0, Number(seconds) || 0);
  const minutes = Math.floor(total / 60);
  const rest = total - minutes * 60;
  if (minutes >= 60) {
    const hours = Math.floor(minutes / 60);
    return `${hours}:${pad(minutes % 60)}:${pad(Math.floor(rest))}.${Math.floor((rest % 1) * 10)}`;
  }
  return `${minutes}:${pad(Math.floor(rest))}.${Math.floor((rest % 1) * 10)}`;
}

function formatDuration(seconds) {
  const total = Math.max(0, Number(seconds) || 0);
  if (total < 60) {
    return `${total.toFixed(1).replace('.', ',')} s`;
  }
  return formatClock(total).replace(/\.\d$/, '');
}

function clipLabel(clip) {
  return `${formatDuration(clip.in)} → ${formatDuration(clip.out)}`;
}

function sourceIcon(kind) {
  return icon(kind === 'audio' ? 'music' : 'film');
}

// A colour token of the active theme. The tokens are declared on :root, so a
// timeline not yet placed in the page reads them too.
function themeColor(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

export function createMontageTimeline({
  montage = createMontage(),
  guildId,
  initialSource = null,
  initialFiles = null,
  onChange = () => {},
  onGainChange = () => {},
  onSelect = () => {},
  onSeek = () => {},
  onExport = null,
  onTogglePlay = null,
} = {}) {
  let pxPerSec = BASE_PX_PER_SEC;
  let drag = null;
  let disposed = false;
  let contextMenu = null;
  // Object URLs read by the local probe before the file becomes a source.
  const pendingObjectUrls = new Set();
  // Files being read or uploaded, until their clip is placed: `{ upload }`,
  // the entry of the upload queue once it exists.
  const imports = new Set();
  let lastPending = 0;
  // Waveform of each decoded source, by source id.
  const sourcePeaks = new Map();

  const zoomInput = h('input', { class: 'montage-zoom', type: 'range', min: '0', max: '100', step: '1', value: '24', 'aria-label': 'Zoom de la timeline' });
  const splitButton = h('button', { class: 'btn is-quiet', type: 'button', title: 'Couper au playhead (S)', onClick: () => splitAtPlayhead() }, 'Couper');
  const deleteButton = h('button', { class: 'btn is-quiet', type: 'button', title: 'Supprimer le clip (Suppr)', onClick: () => deleteSelected() }, 'Supprimer');
  const addVideoTrack = h('button', { class: 'btn is-quiet', type: 'button', title: 'Ajouter une piste vidéo', 'aria-label': 'Ajouter une piste vidéo', onClick: () => addLane('video') }, '+V');
  const addAudioTrack = h('button', { class: 'btn is-quiet', type: 'button', title: 'Ajouter une piste audio', 'aria-label': 'Ajouter une piste audio', onClick: () => addLane('audio') }, '+A');
  const snapToggle = h('input', { type: 'checkbox', checked: true, 'aria-label': 'Aimantation', title: 'Aligne les bords des clips et le playhead à moins de 6 px' });
  snapToggle.addEventListener('change', () => notify(snapToggle.checked ? 'Aimant activé.' : 'Aimant désactivé.'));
  const ruler = h('canvas', { class: 'montage-ruler', 'aria-hidden': 'true' });
  const lanesHost = h('div', { class: 'montage-lanes' });
  const labelsList = h('div', { class: 'montage-labels-list' });
  const playhead = h('div', { class: 'montage-playhead' });
  const snapLine = h('div', { class: 'montage-snap-line', hidden: true, 'aria-hidden': 'true' });
  const inner = h('div', { class: 'montage-inner' }, ruler, lanesHost, playhead, snapLine);
  const scroll = h('div', { class: 'montage-scroll' }, inner);
  const clock = h('span', { class: 'tl-clock' }, '0:00.0');
  const playButton = h(
    'button',
    { class: 'btn is-quiet icon-btn', type: 'button', title: 'Lecture (Espace)', 'aria-label': 'Lire le média', onClick: () => onTogglePlay && onTogglePlay() },
    icon('play'),
  );
  const labels = h(
    'div',
    { class: 'montage-labels' },
    h(
      'div',
      { class: 'montage-lane-label is-title' },
      h('span', { class: 'montage-tl-caption' }, 'Timeline'),
      h('div', { class: 'montage-track-add' }, addVideoTrack, addAudioTrack),
    ),
    labelsList,
  );
  const tlBody = h('div', { class: 'montage-tl-body' }, labels, scroll);
  const tlBar = h(
    'div',
    { class: 'montage-tl-bar' },
    playButton,
    clock,
    h('label', { class: 'switch' }, snapToggle, 'Aimant'),
    splitButton,
    deleteButton,
    h('span', { class: 'spacer' }),
    onExport ? h('button', { class: 'btn is-quiet', type: 'button', title: 'Exporter', onClick: () => onExport() }, 'Exporter') : null,
    zoomInput,
  );
  const element = h('div', { class: 'montage-tl' }, tlBar, tlBody);

  // --- Model helpers ------------------------------------------------------
  function duration() {
    return projectDuration(montage);
  }

  function changed() {
    onChange(montage);
  }

  function updateClock() {
    const text = `${formatClock(montage.playhead)} / ${formatClock(duration())}`;
    if (clock.textContent !== text) {
      clock.textContent = text;
    }
  }

  function timeToX(seconds) {
    return Math.max(0, seconds * pxPerSec);
  }

  function xToTime(clientX) {
    const rect = inner.getBoundingClientRect();
    return Math.max(0, (clientX - rect.left) / pxPerSec);
  }

  // A project that fits the visible width with the room the whole-project
  // zoom leaves after its end does not scroll; a wider one gets more room
  // after its end, to drop a clip there.
  function innerWidth() {
    const content = duration() * pxPerSec;
    // Rounded to the pixel: the whole-project zoom is a division, its product
    // may land a hair past the visible width.
    if (Math.round(content) + FIT_MARGIN_PX <= scroll.clientWidth) {
      return scroll.clientWidth;
    }
    return content + END_ROOM_PX;
  }

  function updatePlayhead() {
    playhead.style.left = `${timeToX(montage.playhead)}px`;
  }

  // Draws the model's playhead, which the playback controller just moved.
  function showPlayhead() {
    updatePlayhead();
    updateClock();
    keepPlayheadVisible();
  }

  // --- Ruler --------------------------------------------------------------
  // The ruler covers the visible part of the timeline only: it stays in view
  // while the lanes scroll (styles: sticky) and is drawn again on each scroll.
  // Drawn over the whole project, the canvas of a long media passed the
  // browser's size limit and showed as a broken picture.
  function drawRuler() {
    const width = Math.max(1, Math.round(scroll.clientWidth));
    const height = RULER_HEIGHT;
    const offset = scroll.scrollLeft;
    const ratio = window.devicePixelRatio || 1;
    ruler.width = Math.round(width * ratio);
    ruler.height = Math.round(height * ratio);
    ruler.style.width = `${width}px`;
    ruler.style.height = `${height}px`;
    const context = ruler.getContext('2d');
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.globalAlpha = 1;
    context.fillStyle = themeColor('--tl-ruler-bg');
    context.fillRect(0, 0, width, height);
    // Up to two hours between labels: a recording of a whole day, shown whole,
    // keeps readable labels.
    const candidates = [0.5, 1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 1200, 1800, 3600, 7200];
    // Past the first minute the labels show whole seconds: a half-second step
    // there would print each label twice.
    const shortest = (offset + width) / pxPerSec >= 60 ? 1 : 0;
    const major = candidates.find((step) => step >= shortest && step * pxPerSec >= 64) || 7200;
    const text = themeColor('--tl-ruler-text');
    context.strokeStyle = text;
    context.fillStyle = text;
    context.font = '10px "Segoe UI", system-ui, sans-serif';
    context.textBaseline = 'top';
    // Each tick is placed from its own instant, so the ruler moves with the
    // lanes; the first one may sit just left of the edge, its label half in
    // view.
    for (let seconds = Math.floor(offset / pxPerSec / major) * major; seconds * pxPerSec - offset <= width; seconds += major) {
      const x = Math.round(seconds * pxPerSec - offset) + 0.5;
      context.globalAlpha = MAJOR_TICK_ALPHA;
      context.beginPath();
      context.moveTo(x, height - 7);
      context.lineTo(x, height);
      context.stroke();
      context.globalAlpha = 1;
      context.fillText(formatDuration(seconds), x + 4, RULER_LABEL_TOP);
    }
    const minor = major / 5;
    context.globalAlpha = MINOR_TICK_ALPHA;
    for (let seconds = Math.floor(offset / pxPerSec / minor) * minor; seconds * pxPerSec - offset <= width; seconds += minor) {
      const x = Math.round(seconds * pxPerSec - offset) + 0.5;
      context.beginPath();
      context.moveTo(x, height - 3);
      context.lineTo(x, height);
      context.stroke();
    }
  }

  // --- Lanes --------------------------------------------------------------
  function orderedTracks() {
    return [...montage.tracks].sort(
      (left, right) =>
        TRACK_ORDER.indexOf(left.kind) - TRACK_ORDER.indexOf(right.kind) ||
        left.layer - right.layer,
    );
  }

  function renderLanes() {
    lanesHost.replaceChildren();
    labelsList.replaceChildren();
    for (const track of orderedTracks()) {
      const clips = trackClips(montage, track.kind, track.layer);
      const lane = h('div', {
        'data-track': track.kind,
        'data-layer': String(track.layer),
        class: `montage-lane is-${track.kind}${track.hidden ? ' is-hidden' : ''}${track.muted ? ' is-muted' : ''}`,
      });
      for (const clip of clips) {
        lane.append(clipNode(clip));
      }
      if (clips.length === 0) {
        lane.append(
          h(
            'span',
            { class: 'montage-empty-lane' },
            track.kind === 'video' ? 'Dépose une vidéo ici' : 'Dépose un son ici',
          ),
        );
      }
      lane.addEventListener('dragover', onLaneDragOver);
      lane.addEventListener('dragleave', () => lane.classList.remove('is-drop'));
      lane.addEventListener('drop', onLaneDrop);
      lanesHost.append(lane);
      labelsList.append(trackLabel(track, clips.length));
    }
    inner.style.width = `${innerWidth()}px`;
    updatePlayhead();
  }

  function trackLabel(track, count) {
    const id = trackId(track);
    // A lane changed by its buttons is drawn again; the mix follows at once.
    const toggleLane = (change) => {
      change();
      renderLanes();
      onGainChange();
      changed();
    };
    const controls = [];
    if (track.kind === 'video') {
      controls.push(
        h(
          'button',
          {
            class: `montage-track-btn${track.hidden ? ' is-off' : ''}`,
            type: 'button',
            title: track.hidden ? 'Afficher cette piste' : 'Masquer cette piste',
            'aria-label': track.hidden ? `Afficher ${id}` : `Masquer ${id}`,
            'aria-pressed': String(!track.hidden),
            onClick: () => {
              track.hidden = !track.hidden;
              renderLanes();
              changed();
            },
          },
          icon(track.hidden ? 'eye-off' : 'eye'),
        ),
      );
    }
    controls.push(
      h(
        'button',
        {
          class: `montage-track-btn${track.muted ? ' is-off' : ''}`,
          type: 'button',
          title: track.muted ? 'Rétablir le son de cette piste' : 'Couper le son de cette piste',
          'aria-label': track.muted ? `Rétablir ${id}` : `Couper ${id}`,
          'aria-pressed': String(!track.muted),
          onClick: () => toggleLane(() => {
            track.muted = !track.muted;
          }),
        },
        icon(track.muted ? 'mute' : 'sound'),
      ),
      h(
        'button',
        {
          class: `montage-track-btn is-solo${track.solo ? ' is-on' : ''}`,
          type: 'button',
          title: track.solo ? 'Ne plus écouter cette piste seule' : 'Écouter cette piste seule',
          'aria-label': track.solo ? `Ne plus isoler ${id}` : `Isoler ${id}`,
          'aria-pressed': String(Boolean(track.solo)),
          onClick: () => toggleLane(() => setTrackSolo(track, !track.solo)),
        },
        'S',
      ),
    );
    const volumeText = () => `Volume de ${id} : ${Math.round(track.volume * 100)}\u00A0%`;
    const volume = h('input', {
      class: 'montage-lane-volume',
      type: 'range',
      min: '0',
      max: String(MAX_VOLUME * 100),
      step: '1',
      value: String(Math.round(track.volume * 100)),
      title: volumeText(),
      'aria-label': `Volume de ${id}`,
    });
    const node = h(
      'div',
      { class: `montage-lane-label is-${track.kind}${laneGain(montage, track) === 0 ? ' is-silenced' : ''}` },
      h(
        'div',
        { class: 'montage-lane-head' },
        h('span', { class: 'dot' }),
        h('span', { class: 'montage-track-name' }, id),
        track.label ? h('span', { class: 'montage-track-label', title: track.label }, track.label) : null,
        h('span', { class: 'count' }, String(count)),
      ),
      h(
        'div',
        { class: 'montage-lane-tools' },
        h('span', { class: 'montage-track-actions' }, ...controls),
        volume,
      ),
    );
    // Dragging the slider changes the sound live without redrawing the lanes
    // (the slider would lose the pointer); its release is a model change.
    volume.addEventListener('input', () => {
      setTrackVolume(track, Number(volume.value) / 100);
      volume.title = volumeText();
      node.classList.toggle('is-silenced', laneGain(montage, track) === 0);
      onGainChange();
    });
    volume.addEventListener('change', () => changed());
    return node;
  }

  function addLane(kind) {
    if (!addTrack(montage, kind)) {
      notify(`La timeline est limitée à ${MAX_LAYERS} pistes vidéo et ${MAX_LAYERS} pistes audio.`, true);
      return;
    }
    render();
    changed();
  }

  function clipNode(clip) {
    const source = findSource(montage, clip.source);
    const lane = findTrack(montage, clip.track, clip.layer);
    const silent = clipMontageMuted(montage, clip);
    const hidden = clip.hidden || (lane && lane.hidden);
    const node = h(
      'div',
      {
        'data-clip-id': clip.id,
        class: `montage-clip is-${clip.track}${montage.selectedClipId === clip.id ? ' is-selected' : ''}${silent ? ' is-off' : ''}${hidden ? ' is-hidden' : ''}`,
        title: source ? `${source.title}\n${clipLabel(clip)}` : clipLabel(clip),
        onPointerDown: (event) => beginClipDrag(event, clip, 'move'),
        onClick: (event) => {
          event.stopPropagation();
          selectClip(clip.id);
        },
      },
      h('span', { class: 'montage-clip-name' }, source ? source.title : 'Clip'),
      h('span', { class: 'montage-clip-meta' }, `${clipLabel(clip)} · ${formatDuration(clipDuration(clip))}`),
      h('span', { class: 'montage-clip-handle is-start', onPointerDown: (event) => beginClipDrag(event, clip, 'start') }),
      h('span', { class: 'montage-clip-handle is-end', onPointerDown: (event) => beginClipDrag(event, clip, 'end') }),
    );
    const wave = waveCanvas(clip);
    if (wave) {
      node.append(wave);
    }
    placeClipNode(node, clip);
    return node;
  }

  // --- Waveforms ------------------------------------------------------------
  // The canvas covers the clip; it is drawn at the clip's width, or narrower
  // and stretched for a very long clip.
  function waveCanvas(clip) {
    const peaks = sourcePeaks.get(clip.source);
    if (!peaks) {
      return null;
    }
    const canvas = h('canvas', { class: 'montage-clip-wave', 'aria-hidden': 'true' });
    const width = Math.max(1, Math.round(timeToX(clipEnd(clip)) - timeToX(clip.start)));
    const drawn = Math.min(width, MAX_WAVE_PX);
    const ratio = Math.min(window.devicePixelRatio || 1, 2);
    canvas.width = Math.round(drawn * ratio);
    canvas.height = Math.round(WAVE_HEIGHT * ratio);
    const context = canvas.getContext('2d');
    if (!context) {
      return canvas;
    }
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.clearRect(0, 0, drawn, WAVE_HEIGHT);
    context.fillStyle = themeColor(clip.track === 'video' ? '--tl-wave-video' : '--tl-wave-audio');
    for (const bar of clipWaveBars(clip, peaks, { pxPerSec: (pxPerSec * drawn) / width })) {
      const size = Math.max(1, bar.peak * (WAVE_HEIGHT - 2));
      context.fillRect(bar.x, (WAVE_HEIGHT - size) / 2, 1.2, size);
    }
    return canvas;
  }

  // Draws the waveform of a decoded source in each of its clips.
  function setSourcePeaks(sourceId, peaks) {
    if (disposed || !peaks) {
      return;
    }
    sourcePeaks.set(sourceId, peaks);
    redrawWaves(sourceId);
  }

  // Draws again the waveform of each clip of `sourceId`, or of every clip; a
  // clip whose source is not decoded yet stays without one.
  function redrawWaves(sourceId = null) {
    for (const clip of montage.clips) {
      if (sourceId !== null && clip.source !== sourceId) {
        continue;
      }
      const node = inner.querySelector(`[data-clip-id="${clip.id}"]`);
      if (!node) {
        continue;
      }
      const old = node.querySelector('.montage-clip-wave');
      if (old) {
        old.remove();
      }
      const wave = waveCanvas(clip);
      if (wave) {
        node.append(wave);
      }
    }
  }

  function placeClipNode(node, clip) {
    node.style.left = `${timeToX(clip.start)}px`;
    node.style.width = `${Math.max(4, timeToX(clipEnd(clip)) - timeToX(clip.start))}px`;
  }

  function render() {
    fitOnOpen();
    // The slider's range starts at the widest zoom, which follows the
    // project's length and the visible width.
    zoomInput.value = String(ppsToZoomValue(pxPerSec));
    inner.style.width = `${innerWidth()}px`;
    renderLanes();
    updateClock();
    updatePlayhead();
    drawRuler();
  }

  // Stores the recipe the editor tools built for a clip. The recipe changes
  // the clip's length, so the model refuses it like a move when the clip would
  // overlap the next one or fall under the minimum length. An accepted recipe redraws the lanes at once: the clip's width and
  // the project clock follow the edit.
  function applyClipEdit(clipId, edit) {
    if (!setClipEdit(montage, clipId, edit)) {
      return false;
    }
    render();
    return true;
  }

  // --- Selection ----------------------------------------------------------
  function markSelected(clipId) {
    montage.selectedClipId = clipId;
    for (const node of inner.querySelectorAll('.montage-clip')) {
      node.classList.toggle('is-selected', node.dataset.clipId === clipId);
    }
  }

  function selectClip(clipId) {
    markSelected(clipId);
    const clip = findClip(montage, clipId);
    if (clip) {
      onSelect(clip);
    }
  }

  // --- Mutations ----------------------------------------------------------
  function addSourceToLane(source, track, layer = 0, start = null) {
    if (!source) {
      return null;
    }
    let clip = addClip(montage, { sourceId: source.id, track, layer, start });
    if (!clip && start !== null) {
      clip = addClip(montage, { sourceId: source.id, track, layer });
    }
    if (!clip) {
      notify(
        montage.clips.length >= MAX_CLIPS
          ? `Un montage est limité à ${MAX_CLIPS} clips.`
          : 'Ce média ne peut pas être posé sur cette piste.',
        true,
      );
      return null;
    }
    render();
    changed();
    return clip;
  }

  function addSourceToTrack(source, track) {
    return addSourceToLane(source, track, 0, null);
  }

  function deleteSelected() {
    const clip = findClip(montage, montage.selectedClipId);
    if (!clip) {
      return;
    }
    removeClip(montage, clip.id);
    render();
    changed();
  }

  function splitAtPlayhead() {
    if (montage.clips.length === 0) {
      return;
    }
    if (montage.clips.length >= MAX_CLIPS) {
      notify(`Un montage est limité à ${MAX_CLIPS} clips.`, true);
      return;
    }
    const created = splitAt(montage, montage.playhead);
    if (created.length === 0) {
      notify('Place la tête de lecture à l’intérieur d’un clip pour le couper.', true);
      return;
    }
    render();
    changed();
  }

  function seekTo(seconds) {
    onSeek(Math.max(0, seconds));
  }

  // --- Dragging -----------------------------------------------------------
  function beginClipDrag(event, clip, mode) {
    if (event.button !== 0) {
      return;
    }
    if (event.pointerType === 'mouse' && event.buttons !== 1) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    selectClip(clip.id);
    if (mode === 'move' && !canPlace(montage, clip, clip.start, clip.track, clip.layer, clip.id)) {
      return;
    }
    drag = {
      clip,
      mode,
      startX: event.clientX,
      start: clip.start,
      startIn: clip.in,
      out: clip.out,
      hoverId: null,
    };
    try {
      event.currentTarget.setPointerCapture(event.pointerId);
    } catch {
      // Synthetic events have no active pointer.
    }
    const node = inner.querySelector(`[data-clip-id="${clip.id}"]`);
    if (node) {
      node.classList.add('is-dragging');
    }
    const onMove = (moveEvent) => onDragMove(moveEvent);
    const onUp = (upEvent) => {
      const hoverId = drag ? drag.hoverId : null;
      drag = null;
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
      if (node) {
        node.classList.remove('is-dragging');
      }
      snapLine.hidden = true;
      if (hoverId) {
        swapClips(montage, clip.id, hoverId);
      }
      render();
      changed();
      upEvent.preventDefault();
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    // Losing the pointer (a touch cancelled by the system, the window losing
    // it) ends the drag like a release instead of leaving it stuck.
    window.addEventListener('pointercancel', onUp);
  }

  function snapSeconds(seconds, clip) {
    if (!snapToggle.checked) {
      return { value: seconds, at: null };
    }
    const threshold = SNAP_PX / pxPerSec;
    const candidates = [0, montage.playhead];
    for (const other of montage.clips) {
      if (other.id === clip.id) {
        continue;
      }
      candidates.push(other.start, clipEnd(other));
    }
    let best = seconds;
    let bestDelta = threshold;
    let at = null;
    for (const candidate of candidates) {
      const delta = Math.abs(candidate - seconds);
      if (delta < bestDelta) {
        best = candidate;
        bestDelta = delta;
        at = candidate;
      }
    }
    return { value: best, at };
  }

  function showSnap(at) {
    if (at === null || at === undefined) {
      snapLine.hidden = true;
      return;
    }
    snapLine.hidden = false;
    snapLine.style.left = `${timeToX(at)}px`;
  }

  function onDragMove(event) {
    if (!drag) {
      return;
    }
    const clip = drag.clip;
    const node = inner.querySelector(`[data-clip-id="${clip.id}"]`);
    if (!node) {
      return;
    }
    if (drag.mode === 'move') {
      for (const other of inner.querySelectorAll('.montage-clip.is-swap-target')) {
        other.classList.remove('is-swap-target');
      }
      const stack = document.elementsFromPoint(event.clientX, event.clientY);
      const hoveredNode = stack
        .map((candidate) => candidate.closest && candidate.closest('.montage-clip'))
        .find((candidate) => candidate && candidate !== node) || null;
      const hovered = hoveredNode ? findClip(montage, hoveredNode.dataset.clipId) : null;
      if (hovered && hovered.track === clip.track && hovered.id !== clip.id) {
        hoveredNode.classList.add('is-swap-target');
        drag.hoverId = hovered.id;
        return;
      }
      drag.hoverId = null;
      const laneNode = [...lanesHost.querySelectorAll('.montage-lane')].find((candidate) => {
        const box = candidate.getBoundingClientRect();
        return event.clientY >= box.top && event.clientY < box.bottom;
      });
      let layer = clip.layer;
      if (laneNode && laneNode.dataset.track === clip.track) {
        layer = Number(laneNode.dataset.layer) || 0;
      }
      const delta = (event.clientX - drag.startX) / pxPerSec;
      let desired = Math.max(0, drag.start + delta);
      const startSnap = snapSeconds(desired, clip);
      const endSnap = snapSeconds(desired + clipDuration(clip), clip);
      const snappedEnd = endSnap.value - clipDuration(clip);
      if (Math.abs(startSnap.value - desired) <= Math.abs(snappedEnd - desired)) {
        desired = Math.max(0, startSnap.value);
        showSnap(startSnap.at);
      } else {
        desired = Math.max(0, snappedEnd);
        showSnap(endSnap.at);
      }
      if (moveClip(montage, clip.id, desired, layer)) {
        placeClipNode(node, clip);
      }
      return;
    }
    // Restore the edge from the start of the drag, then apply one trim with
    // the total delta: rounding every small move to the millisecond used to
    // swallow slow drags at high zoom. A refused trim (the edge pushed into the
    // next clip or past the source) keeps the last accepted edge, as before.
    const accepted = { start: clip.start, in: clip.in, out: clip.out };
    clip.start = drag.start;
    clip.in = drag.startIn;
    clip.out = drag.out;
    const total = (event.clientX - drag.startX) / pxPerSec;
    let trimmed;
    if (drag.mode === 'start') {
      const snap = snapSeconds(drag.start + total, clip);
      showSnap(snap.at);
      trimmed = trimClip(montage, clip.id, 'start', snap.value - drag.start);
    } else {
      const end = clipEnd(clip);
      const snap = snapSeconds(end + total, clip);
      showSnap(snap.at);
      trimmed = trimClip(montage, clip.id, 'end', snap.value - end);
    }
    if (!trimmed) {
      Object.assign(clip, accepted);
    }
    placeClipNode(node, clip);
  }

  // --- Drag and drop from the media bin --------------------------------
  function onLaneDragOver(event) {
    const types = event.dataTransfer ? Array.from(event.dataTransfer.types) : [];
    if (!types.includes(SOURCE_MIME)) {
      return;
    }
    event.preventDefault();
    event.dataTransfer.dropEffect = 'copy';
    for (const lane of lanesHost.querySelectorAll('.montage-lane.is-drop')) {
      lane.classList.remove('is-drop');
    }
    event.currentTarget.classList.add('is-drop');
  }

  function onLaneDrop(event) {
    const types = event.dataTransfer ? Array.from(event.dataTransfer.types) : [];
    if (!types.includes(SOURCE_MIME)) {
      return;
    }
    event.preventDefault();
    for (const lane of lanesHost.querySelectorAll('.montage-lane.is-drop')) {
      lane.classList.remove('is-drop');
    }
    const source = findSource(montage, event.dataTransfer.getData(SOURCE_MIME));
    const lane = event.currentTarget;
    if (!source || !lane) {
      return;
    }
    if (lane.dataset.track === 'video' && source.kind !== 'video') {
      return;
    }
    const layer = Number(lane.dataset.layer) || 0;
    addSourceToLane(source, lane.dataset.track, layer, xToTime(event.clientX));
  }

  // --- Context menu --------------------------------------------------------
  // Closes the menu and stops its listener: an action chosen in it closes it
  // as surely as a click outside. Escape reaches it through the editor's
  // frame ([`closeTopLayer`]), which handles every key first.
  let stopMenuDismiss = null;
  function closeContextMenu() {
    if (contextMenu) {
      contextMenu.remove();
      contextMenu = null;
    }
    if (stopMenuDismiss) {
      stopMenuDismiss();
      stopMenuDismiss = null;
    }
  }

  function openContextMenu(event) {
    event.preventDefault();
    closeContextMenu();
    const clipNode = event.target.closest('.montage-clip');
    const clip = clipNode ? findClip(montage, clipNode.dataset.clipId) : null;
    const time = xToTime(event.clientX);
    const entries = [];
    if (clip) {
      entries.push([
        'Couper ici',
        () => {
          if (splitAt(montage, time).length === 0) {
            notify('Place le curseur à l’intérieur d’un clip pour le couper.', true);
            return;
          }
          render();
          changed();
        },
      ]);
    }
    entries.push(['Ajouter un fichier…', () => fileInput.click()]);
    entries.push(['Ajouter un média du board…', () => void openBoardPicker()]);
    if (clip) {
      entries.push(['Supprimer ce clip', () => { montage.selectedClipId = clip.id; deleteSelected(); }]);
    }
    const menu = h(
      'div',
      { class: 'montage-menu', role: 'menu', 'aria-label': 'Actions de la timeline' },
      ...entries.map(([label, action]) =>
        h('button', {
          class: 'montage-menu-item',
          type: 'button',
          role: 'menuitem',
          onClick: () => {
            closeContextMenu();
            action();
          },
        }, label),
      ),
    );
    (document.getElementById('dialog-root') || document.body).append(menu);
    const width = menu.offsetWidth || 220;
    const height = menu.offsetHeight || 120;
    menu.style.left = `${Math.max(8, Math.min(event.clientX, window.innerWidth - width - 8))}px`;
    menu.style.top = `${Math.max(8, Math.min(event.clientY, window.innerHeight - height - 8))}px`;
    contextMenu = menu;
    const dismiss = (dismissEvent) => {
      if (dismissEvent.target instanceof Node && menu.contains(dismissEvent.target)) {
        return;
      }
      closeContextMenu();
    };
    document.addEventListener('pointerdown', dismiss, true);
    stopMenuDismiss = () => document.removeEventListener('pointerdown', dismiss, true);
  }

  // --- Scrubbing -----------------------------------------------------------
  function beginScrub(event) {
    if (event.button !== 0) {
      return;
    }
    event.preventDefault();
    if (event.target.closest('.montage-clip')) {
      return;
    }
    seekTo(xToTime(event.clientX));
    const onMove = (moveEvent) => seekTo(xToTime(moveEvent.clientX));
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
  }

  ruler.addEventListener('pointerdown', beginScrub);
  lanesHost.addEventListener('pointerdown', beginScrub);
  inner.addEventListener('contextmenu', openContextMenu);

  // --- Zoom ---------------------------------------------------------------
  // The scale at which the whole project fits the visible width, with a
  // little room after its end; null while the timeline has no width or no
  // clip.
  function fitPxPerSec() {
    const room = scroll.clientWidth - FIT_MARGIN_PX;
    const total = duration();
    return room > 0 && total > 0 ? room / total : null;
  }

  // The widest zoom: the usual one, or wider when the whole project would not
  // fit the visible width at it. The tightest zoom never changes.
  function minPxPerSec() {
    const fit = fitPxPerSec();
    return fit === null ? MIN_PX_PER_SEC : Math.min(MIN_PX_PER_SEC, fit);
  }

  function zoomValueToPps(value) {
    const min = minPxPerSec();
    const ratio = Number(value) / 100;
    return min + (MAX_PX_PER_SEC - min) * ratio * ratio;
  }

  function ppsToZoomValue(pps) {
    const min = minPxPerSec();
    const ratio = Math.sqrt((Math.max(min, pps) - min) / (MAX_PX_PER_SEC - min));
    return Math.round(ratio * 100);
  }

  // A media longer than the visible width opens zoomed out on its whole
  // length; a shorter one keeps the usual zoom. Done once, as soon as the
  // timeline has both a width and a clip (it is built off the page, and laid
  // out before the user can zoom): a zoom picked afterwards is never changed.
  // True when it zoomed out.
  let fitPending = true;
  function fitOnOpen() {
    const fit = fitPending ? fitPxPerSec() : null;
    if (fit === null) {
      return false;
    }
    fitPending = false;
    if (fit >= pxPerSec) {
      return false;
    }
    pxPerSec = fit;
    scroll.scrollLeft = 0;
    return true;
  }

  zoomInput.addEventListener('input', () => {
    const anchor = montage.playhead;
    pxPerSec = zoomValueToPps(zoomInput.value);
    renderLanes();
    updatePlayhead();
    const x = timeToX(anchor);
    scroll.scrollLeft = Math.max(0, x - scroll.clientWidth / 2);
    drawRuler();
  });

  scroll.addEventListener(
    'wheel',
    (event) => {
      if (event.ctrlKey || event.metaKey) {
        event.preventDefault();
        const pointerTime = xToTime(event.clientX);
        const factor = event.deltaY < 0 ? 1.12 : 0.89;
        pxPerSec = Math.max(minPxPerSec(), Math.min(MAX_PX_PER_SEC, pxPerSec * factor));
        zoomInput.value = String(ppsToZoomValue(pxPerSec));
        renderLanes();
        updatePlayhead();
        const x = timeToX(pointerTime);
        scroll.scrollLeft = Math.max(0, x - (event.clientX - scroll.getBoundingClientRect().left));
        drawRuler();
      } else if (Math.abs(event.deltaY) > Math.abs(event.deltaX)) {
        event.preventDefault();
        scroll.scrollLeft += event.deltaY;
      }
    },
    { passive: false },
  );

  scroll.addEventListener('scroll', drawRuler, { passive: true });
  // The visible width follows the editor's layout, not only the window: the
  // ruler is drawn again to cover it. The first width, once the timeline is
  // placed in the page, also lets a long media open zoomed out.
  function onWidthChange() {
    if (fitOnOpen()) {
      render();
    } else {
      drawRuler();
    }
  }
  const widthWatch = typeof ResizeObserver === 'function' ? new ResizeObserver(onWidthChange) : null;
  if (widthWatch) {
    widthWatch.observe(scroll);
  }

  function keepPlayheadVisible() {
    const x = timeToX(montage.playhead);
    const left = scroll.scrollLeft;
    const right = left + scroll.clientWidth;
    if (x < left + 24 || x > right - 48) {
      scroll.scrollLeft = Math.max(0, x - scroll.clientWidth / 3);
    }
  }

  // --- Import -------------------------------------------------------------
  const fileInput = h('input', {
    type: 'file',
    accept: ACCEPTED_EXTENSIONS,
    multiple: true,
    hidden: true,
    onChange: () => onFilesPicked(fileInput.files),
  });
  element.append(fileInput);

  // Real duration and picture width of a media file, 0 when it cannot be read.
  // The board stores durations rounded up to the second (a 5.2 s video says
  // 6 s), but the server renders the file as it is: a clip placed with the
  // rounded value would leave a gap in the export that the timeline does not
  // show. A video file whose `videoWidth` is 0 has no picture at all.
  function probeMedia(mediaUrl, kind) {
    const probe = document.createElement(kind === 'audio' ? 'audio' : 'video');
    probe.preload = 'metadata';
    probe.src = mediaUrl;
    return new Promise((resolve) => {
      const done = (durationSec) => {
        clearTimeout(timer);
        const videoWidth = kind === 'video' ? Number(probe.videoWidth) || 0 : 0;
        probe.removeAttribute('src');
        resolve({ durationSec, videoWidth });
      };
      const timer = setTimeout(() => done(0), 4000);
      probe.addEventListener('loadedmetadata', () => done(Number.isFinite(probe.duration) ? probe.duration : 0), { once: true });
      probe.addEventListener('error', () => done(0), { once: true });
    });
  }

  function releasePreparedMedia(mediaUrl) {
    if (pendingObjectUrls.delete(mediaUrl)) {
      URL.revokeObjectURL(mediaUrl);
    }
  }

  // Reads a picked file before any byte is sent: an unreadable container (AVI,
  // or a MediaRecorder WebM whose duration is Infinity) would be refused only
  // after its upload. The duration and picture width measured here are kept on
  // the source, so the clip uses what the server will render.
  async function prepareLocalSource(file) {
    const kind = montageFileKind(file.name);
    if (!kind) {
      return null;
    }
    const mediaUrl = URL.createObjectURL(file);
    const measured = await probeMedia(mediaUrl, kind);
    if (!(measured.durationSec > 0)) {
      URL.revokeObjectURL(mediaUrl);
      if (!disposed) {
        notify('Ce média n’a pas de flux lisible.', true);
      }
      return null;
    }
    // An mp4 without any picture track is an audio media for the server: it
    // must land on an audio lane, where its sound is the whole clip.
    const sourceKind = kind === 'video' && measured.videoWidth === 0 ? 'audio' : kind;
    pendingObjectUrls.add(mediaUrl);
    return {
      title: file.name.replace(/\.[^.]+$/, ''),
      kind: sourceKind,
      durationSec: measured.durationSec,
      mediaUrl,
    };
  }

  function onFilesPicked(files) {
    const picked = Array.from(files || []);
    const list = picked.filter((file) => montageFileKind(file.name));
    fileInput.value = '';
    if (picked.length === 0) {
      notify('Choisis un fichier vidéo ou audio.', true);
      return;
    }
    if (list.length < picked.length) {
      notify('Ce format ne peut pas servir dans un montage.', true);
    }
    void importBatch(list.map((file) => ({ file, placement: null })));
  }

  // Files opened together, such as the tracks of one recording: each one gets
  // its own lane, named after its `label`, at 0 s. The lanes are drawn before
  // any byte is sent, so the user sees the layout while the files upload.
  function openFiles(entries) {
    const list = Array.from(entries || []).filter((entry) => entry && entry.file);
    const placements = placeFileLanes(
      montage,
      list.map((entry) => ({ name: entry.file.name, label: entry.label })),
    );
    render();
    const batch = [];
    list.forEach((entry, index) => {
      if (placements[index]) {
        batch.push({ file: entry.file, placement: placements[index] });
      }
    });
    if (batch.length < list.length) {
      notify(
        `Certains fichiers n’ont pas trouvé de piste : formats vidéo ou audio, ${MAX_LAYERS} pistes de chaque au plus.`,
        true,
      );
    }
    void importBatch(batch);
  }

  // Reads then uploads each file, one after the other. Every file counts as a
  // pending import from the start, until its clip is placed or it gives up.
  async function importBatch(batch) {
    const records = batch.map((item) => ({ ...item, upload: null }));
    for (const record of records) {
      imports.add(record);
    }
    announcePending();
    for (let index = 0; index < records.length; index += 1) {
      const record = records[index];
      const prepared = await prepareLocalSource(record.file);
      // Closed while the metadata was being read: no upload was started, so
      // only the object URL has to go away.
      if (disposed) {
        if (prepared) {
          releasePreparedMedia(prepared.mediaUrl);
        }
        return;
      }
      if (!prepared) {
        settleImport(record);
        continue;
      }
      uploadPrepared(record, prepared);
    }
  }

  function uploadPrepared(record, prepared) {
    let settled = false;
    const entry = startFileUpload({
      guildId,
      file: record.file,
      purpose: 'montage',
      onResult: (result) => {
        const sourceId = result && result.sourceId;
        if (settled) {
          return;
        }
        // The editor is gone: this file has no clip left to feed.
        if (disposed) {
          releasePreparedMedia(prepared.mediaUrl);
          deleteMontageSource(sourceId);
          return;
        }
        settled = true;
        try {
          placeUploaded(prepared, sourceId, record.placement);
        } finally {
          settleImport(record);
        }
      },
    });
    if (!entry) {
      settleImport(record);
      releasePreparedMedia(prepared.mediaUrl);
      notify('L’import n’a pas pu démarrer.', true);
      return;
    }
    record.upload = entry;
    announcePending();
  }

  // Turns an uploaded file into a source and its clip.
  function placeUploaded(prepared, sourceId, placement) {
    if (!sourceId) {
      releasePreparedMedia(prepared.mediaUrl);
      notify('L’import n’a pas pu être préparé.', true);
      return;
    }
    const source = { ...prepared, itemId: `upload:${sourceId}` };
    const stored = addSource(montage, source);
    if (!stored) {
      releasePreparedMedia(source.mediaUrl);
      deleteMontageSource(sourceId);
      return;
    }
    // The source owns the URL now: destroy() revokes it from the model.
    pendingObjectUrls.delete(source.mediaUrl);
    placeImported(stored, placement);
  }

  // On its own lane when it was opened with others; a video without picture
  // became a sound and goes to the sound lanes instead.
  function placeImported(stored, placement) {
    const family = stored.kind === 'video' ? 'video' : 'audio';
    if (placement && placement.track === family) {
      addSourceToLane(stored, placement.track, placement.layer, placement.start);
      return;
    }
    addSourceToTrack(stored, family);
  }

  // Imports still waiting for their clip. A failed upload waits for the user
  // (retry or remove), not for the server: it no longer counts.
  function pendingImports() {
    let count = 0;
    for (const record of imports) {
      const upload = record.upload;
      if (!upload || upload.status !== 'failed') {
        count += 1;
      }
    }
    return count;
  }

  function settleImport(record) {
    if (imports.delete(record)) {
      announcePending();
    }
  }

  // Tells the editor when the number of pending imports changes: saving waits
  // for them.
  function announcePending() {
    const pending = pendingImports();
    if (pending !== lastPending && !disposed) {
      lastPending = pending;
      changed();
    }
  }

  // The upload queue announces every change of an entry. An upload removed
  // from the queue gives up its import.
  function onUploadsChanged() {
    for (const record of [...imports]) {
      if (record.upload && !state.uploads.includes(record.upload)) {
        imports.delete(record);
      }
    }
    announcePending();
  }
  document.addEventListener('livechat:uploads', onUploadsChanged);

  // Picks an existing board item: unlike a local import it does not upload
  // anything, it only references the item in the compose payload. A media
  // still being imported is listed but cannot be picked yet (the server
  // refuses its file until it is ready); one whose import failed never will
  // be, it is left out. The list follows the board while it is open: on
  // each announcement of the active guild's board list (`livechat:items`)
  // every row takes its item's state and the file the server now signs; an
  // import that ends becomes pickable, a media imported again waits, and one
  // whose import failed, or gone from the whole list, leaves the list.
  //
  // One list at a time: asked again, the list on screen closes and only the
  // last request in flight shows its own. Nothing shows once the editor is
  // closed, whatever the server answers.
  let closeBoardPicker = null;
  let boardPickerRequest = null;
  async function openBoardPicker() {
    if (closeBoardPicker) {
      closeBoardPicker();
    }
    const request = {};
    boardPickerRequest = request;
    const stale = () => disposed || request !== boardPickerRequest;
    let entries;
    try {
      const body = await apiForGuild(guildId, 'GET', '/overlay/media-board/items?limit=200');
      entries = (body.items || [])
        .filter((item) => !item.failed)
        .map((item) => ({ source: sourceFromItem(item), importing: Boolean(item.processing) }))
        .filter((entry) => entry.source);
    } catch (error) {
      if (!stale()) {
        notify(error.message || 'Impossible de charger le board.', true);
      }
      return;
    }
    if (stale()) {
      return;
    }
    if (entries.length === 0) {
      notify('Aucun média vidéo ou audio utilisable sur le board.', true);
      return;
    }
    const panel = h('div', {
      class: 'montage-board-picker',
      role: 'dialog',
      'aria-label': 'Ajouter un média du board',
    });
    const rows = entries.map((entry) => ({ ...entry, button: null, length: null }));
    const close = () => {
      panel.remove();
      document.removeEventListener('livechat:items', onItems);
      closeBoardPicker = null;
    };
    const pick = async (source) => {
      close();
      const measured = await probeMedia(source.mediaUrl, source.kind);
      if (disposed) {
        return;
      }
      const exact = measured.durationSec > 0 ? { ...source, durationSec: measured.durationSec } : source;
      if (!addItemSource(exact)) {
        notify(`Un montage est limité à ${MAX_SOURCES} médias.`, true);
      }
    };
    const onItems = () => {
      if (state.activeGuildId !== guildId) {
        return;
      }
      for (const row of [...rows]) {
        const current = state.items.find((item) => String(item.id) === row.source.itemId);
        if (!current && !state.itemsComplete) {
          // A partial list (first page) does not say the item is gone.
          continue;
        }
        const source = current && !current.failed ? sourceFromItem(current) : null;
        if (!source) {
          rows.splice(rows.indexOf(row), 1);
          row.button.remove();
          continue;
        }
        row.source = source;
        row.importing = Boolean(current.processing);
        row.button.disabled = row.importing;
        row.length.textContent = row.importing ? 'Import en cours' : formatClock(source.durationSec);
      }
      if (rows.length === 0) {
        close();
        notify('Aucun média vidéo ou audio utilisable sur le board.', true);
      }
    };
    const list = h(
      'div',
      { class: 'montage-picker' },
      ...rows.map((row) => {
        row.length = h('span', null, row.importing ? 'Import en cours' : formatClock(row.source.durationSec));
        row.button = h(
          'button',
          {
            class: 'pick',
            type: 'button',
            disabled: row.importing,
            onClick: () => {
              if (!row.importing) {
                void pick(row.source);
              }
            },
          },
          h('span', null, row.source.title),
          row.length,
        );
        return row.button;
      }),
    );
    panel.append(
      h('div', { class: 'montage-board-picker-head' },
        h('h3', null, 'Ajouter un média du board'),
        h('button', { class: 'btn is-quiet', type: 'button', 'aria-label': 'Fermer', onClick: close }, '×'),
      ),
      list,
    );
    (document.getElementById('dialog-root') || document.body).append(panel);
    document.addEventListener('livechat:items', onItems);
    closeBoardPicker = close;
  }

  // --- Layers over the editor ---------------------------------------------
  // The menu and the board list lie over the editor. Escape, routed by the
  // editor's frame, closes the one on top, one per press: true when it did.
  // A list still loading will not show: the key goes on to the editor.
  function closeTopLayer() {
    if (contextMenu) {
      closeContextMenu();
      return true;
    }
    if (closeBoardPicker) {
      closeBoardPicker();
      return true;
    }
    boardPickerRequest = null;
    return false;
  }

  // The frame covers the editor (a question, a busy message): every layer
  // closes, and a list still loading will not show over the cover.
  function closeLayers() {
    closeContextMenu();
    if (closeBoardPicker) {
      closeBoardPicker();
    }
    boardPickerRequest = null;
  }

  function addItemSource(source) {
    const stored = addSource(montage, source);
    if (!stored) {
      return null;
    }
    addSourceToTrack(stored, stored.kind === 'video' ? 'video' : 'audio');
    return stored;
  }

  // --- Cleanup ------------------------------------------------------------
  // The item ids sent in the accepted compose payload, or null before an
  // export. The timeline stays editable while the request is in flight, so the
  // current clips are not a valid snapshot: only the sent ids are kept.
  // Board item ids stay in the set; destroy() only looks up `upload:` ids.
  let keptUploadSources = null;
  function keepSources(itemIds) {
    keptUploadSources = new Set(Array.isArray(itemIds) ? itemIds : []);
  }

  // Frees a temporary upload no clip will ever reference: a file refused after
  // its upload, or one whose editor closed while it was in flight.
  function deleteMontageSource(sourceId) {
    if (!guildId || !sourceId) {
      return;
    }
    apiForGuild(guildId, 'DELETE', `/overlay/media-board/montage-sources/${encodeURIComponent(sourceId)}`).catch(() => {});
  }

  function onResize() {
    renderLanes();
    drawRuler();
  }
  window.addEventListener('resize', onResize);

  // A theme switch changes the tokens without touching the canvases: the
  // ruler and the waveforms repaint themselves in the new colours.
  const stopThemeRepaint = subscribeTheme(() => {
    drawRuler();
    redrawWaves();
  });

  function destroy() {
    disposed = true;
    closeContextMenu();
    if (closeBoardPicker) {
      closeBoardPicker();
    }
    window.removeEventListener('resize', onResize);
    if (widthWatch) {
      widthWatch.disconnect();
    }
    stopThemeRepaint();
    document.removeEventListener('livechat:uploads', onUploadsChanged);
    imports.clear();
    sourcePeaks.clear();
    for (const mediaUrl of pendingObjectUrls) {
      URL.revokeObjectURL(mediaUrl);
    }
    pendingObjectUrls.clear();
    for (const source of montage.sources) {
      if (source.mediaUrl && source.mediaUrl.startsWith('blob:')) {
        URL.revokeObjectURL(source.mediaUrl);
      }
      if (
        source.itemId &&
        source.itemId.startsWith('upload:') &&
        !(keptUploadSources && keptUploadSources.has(source.itemId))
      ) {
        deleteMontageSource(source.itemId.slice('upload:'.length));
      }
    }
    element.remove();
  }

  // --- Init ---------------------------------------------------------------
  render();
  drawRuler();
  updateClock();

  let initialClipId = null;
  if (initialSource) {
    const stored = addItemSource(initialSource);
    if (stored) {
      const initialClip = montage.clips.find((clip) => clip.source === stored.id) || null;
      initialClipId = initialClip?.id || null;
      markSelected(initialClipId);
    }
  }
  if (initialFiles) {
    openFiles(initialFiles);
  }

  // The editor starts on exactly one untouched clip; anything else is a
  // montage the caller must export through the compose job.
  function isEdited() {
    if (montage.clips.length !== 1 || montage.sources.length !== 1) {
      return true;
    }
    const clip = montage.clips[0];
    return !initialClipId || clip.id !== initialClipId || !isWholeSourceClip(montage, clip);
  }

  function composePayload(options = {}) {
    return buildComposePayload(montage, { title: options.title });
  }

  return {
    element,
    destroy,
    model: montage,
    setPlayhead: showPlayhead,
    setPlaying(playing) {
      playButton.replaceChildren(icon(playing ? 'pause' : 'play'));
      playButton.title = playing ? 'Pause (Espace)' : 'Lecture (Espace)';
      playButton.setAttribute('aria-label', playing ? 'Mettre en pause' : 'Lire le média');
    },
    splitAtPlayhead,
    deleteSelected,
    markSelected,
    setClipEdit: applyClipEdit,
    isEdited,
    keepSources,
    composePayload,
    pendingImports,
    setSourcePeaks,
    closeTopLayer,
    closeLayers,
  };
}
