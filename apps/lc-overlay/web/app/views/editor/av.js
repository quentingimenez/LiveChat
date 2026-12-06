// Audio and video editor: a timeline to trim and cut, speed, volume, fades,
// reverse, and for a video crop, rotation, flips and the output format.
//
// Nothing is encoded here. The editor previews the result with the media
// element (skipping what was removed, at the chosen speed and volume) and
// produces a recipe; the server applies it with ffmpeg.

import { h, icon, registerIcons, resetOnDoubleClick } from '../../core/dom.js';
import {
  CROP_RATIOS,
  DEFAULT_DISPLAY_SCALE_PERCENT,
  MAX_DISPLAY_SCALE_PERCENT,
  MIN_DISPLAY_SCALE_PERCENT,
  MIN_KEEP_SEC,
  MAX_SPEED,
  MIN_SPEED,
  OVERLAY_MEDIA_RESERVED_HEIGHT,
  SPEEDS,
  avEditProblem,
  buildRecipe,
  centeredCrop,
  clamp,
  clampTimelineView,
  croppedPictureSize,
  cutRange,
  defaultAvEdit,
  defaultTimelineView,
  displayScaleForStorage,
  displayZoneLimits,
  displayedImageSize,
  fadeGain,
  formatClock,
  formatSpeed,
  isWhole,
  keepRange,
  keptDuration,
  mediaInfoFacts,
  nextKeptTime,
  normalizeDisplayScale,
  normalizeSegments,
  outputDuration,
  panTimelineByDrag,
  panTimelineView,
  parseClock,
  parseDisplayScale,
  parseSpeed,
  removedRanges,
  revealTimelineTime,
  rotatedSize,
  sourceToOutputTime,
  timelineZoomFactor,
  videoViewBox,
  wheelZoomFactor,
  zoomTimelineView,
} from '../../core/editor-helpers.js';
import { DEFAULT_VOLUME_PERCENT, previewVolume } from '../../core/sound.js';
import { state } from '../../core/state.js';
import { notify } from '../../core/toast.js';
import { defaultAdjust } from './annotations.js';
import {
  clipHistoryRecipeMismatch,
  pruneClipHistories,
  saveClipHistory,
  takeClipHistory,
} from './clip-history.js';
import {
  clampSelectionToRange,
  clipKeptDuration,
  clipRangePlaceholders,
  clipResultDuration,
  selectionRange,
} from './clip-range.js';
import { notifyOtherKindClip, saveClipEdit } from './clip-session.js';
import { createCropOverlay } from './crop-overlay.js';
import { createDisplayPreview } from './display-preview.js';
import { choices, facts, section, slider, toggle } from './frame.js';
import { createMiddlePan } from './middle-pan.js';
import { createMontageMix } from './montage-mix.js';
import { findClip, findSource } from './montage-model.js';
import { createMontagePlayback } from './montage-playback.js';
import { createMontageTimeline } from './montage-timeline.js';
import { createPreviewFramePump } from './preview-frames.js';
import { createStageZoom } from './stage-zoom.js';
import { panelKeys, railGroups, toolHint } from './tools.js';
import { createVideoAnnotations } from './video-annotations.js';

registerIcons({
  scissors: 'M8.5 8.5L20 20M8.5 15.5L20 4M9 6.5a2.5 2.5 0 11-5 0 2.5 2.5 0 015 0zM9 17.5a2.5 2.5 0 11-5 0 2.5 2.5 0 015 0z',
});

const STRIP_HEIGHT = 40;
const TRACK_HEIGHT = 96;
// Pointer distance (CSS pixels) grabbing a handle or starting a selection.
const GRAB = 7;
const DRAG_START = 4;

function loadMetadata(media) {
  return new Promise((resolve, reject) => {
    media.addEventListener('loadedmetadata', resolve, { once: true });
    media.addEventListener('error', () => reject(new Error('unreadable media')), { once: true });
  });
}

// Builds the editor inside `frame`. `src` plays the media (an object URL of
// `blob` when its bytes could be read). `onChange()` fires after every
// committed action. `allowDisplayScale` adds the size the media takes on the
// overlay, with a live preview of it. `onCover(atSec)` adds "use the frame on
// screen as the video's thumbnail" (only a video edited on the board has one).
// Rejects when the media cannot be played.
export async function createAvEditor({ src, blob, kind, durationHint, artworkUrl, title, frame, onChange, allowDisplayScale = false, displayScalePercent = null, displayZone = null, onCover = null, boardItemId = null, initialFiles = null, createTimeline = createMontageTimeline }) {
  const isVideo = kind === 'video';
  const media = h(isVideo ? 'video' : 'audio', { src, preload: 'auto', playsinline: true });
  await loadMetadata(media);
  let duration = Number.isFinite(media.duration) && media.duration > 0 ? media.duration : Number(durationHint) || 0;
  if (!(duration > 0)) {
    throw new Error('unknown duration');
  }

  let edit = defaultAvEdit(duration);
  // The drawing and the colour adjustments belong to the edit: the history
  // snapshots carry them, and the recipe sends them to the server.
  edit.objects = [];
  edit.adjust = defaultAdjust();
  let history = [JSON.stringify(edit)];
  let historyIndex = 0;
  // Undo stacks of the clips currently off stage, keyed by clip id. showClip
  // saves the live pair on the way out and takes it back when it still
  // describes the clip.
  const clipHistories = new Map();
  let selection = null; // [start, end] in source seconds
  let cropMode = false;
  let cropRatio = 'free';
  let cropOverlay = null;
  let tool = isVideo ? 'select' : 'trim';
  let destroyed = false;
  let strip = null;
  let graph = null; // { context, gain } once playback has started
  let lastPaintKey = '';

  // --- display scale (board item setting, no re-encode) ---
  let displayScale = normalizeDisplayScale(displayScalePercent);
  const initialScale = displayScale;
  let syncScaleFields = null;
  let syncPreviewToggle = null;
  let previewShown = false;
  let previewFrames = null;
  // The artwork of a sound is its picture on the overlay: it is what a scale
  // sizes.
  const artwork = !isVideo && artworkUrl ? h('img', { class: 'av-artwork', src: artworkUrl, alt: '' }) : null;

  // --- stage ---
  const inner = h('div', { class: 'av-inner' }, isVideo ? media : null);
  const videoFrame = h('div', { class: 'av-frame' }, inner);
  // Built only for a sound: appending `media` here would take a video out of
  // its frame.
  const audioStage = isVideo
    ? null
    : h(
        'div',
        { class: 'av-audio' },
        artwork || h('span', { class: 'av-glyph' }, icon('audio')),
        h('p', { class: 'ellipsis' }, title || ''),
        media,
      );
  const stageContent = isVideo ? videoFrame : audioStage;
  // The source frame laid over the whole video inside `.av-inner`, which
  // clips it to what is shown: the crop box is drawn on it.
  const frameLayer = h('div', { class: 'av-frame-layer' });
  inner.append(frameLayer);
  // Ctrl + wheel zoom of the preview. The frame is a fixed window: zooming
  // and panning change what the video shows, never where it is (see
  // `placeVideo`).
  let stageZoom = null;
  if (isVideo) {
    stageZoom = createStageZoom({
      content: videoFrame,
      windowed: true,
      onResize: () => layoutVideo(),
      onPan: (view) => placeVideo(view, false),
    });
  }
  frame.stage.replaceChildren(...(stageZoom ? [stageZoom.node, stageZoom.chip] : [stageContent]));
  // Shown instead of the picture when no clip is under the playhead.
  const emptyNote = h('p', { class: 'av-empty', hidden: true });
  frame.stage.append(emptyNote);

  // --- display preview ---
  // The overlay sizes the picture of a video, and the artwork of a sound, the
  // same way: natural size × the scale chosen on the board, capped by the zone.
  function resultCrop() {
    return !cropMode && edit.crop ? edit.crop : { x: 0, y: 0, width: 1, height: 1 };
  }

  function resultTurns() {
    return cropMode ? 0 : edit.rotate / 90;
  }

  // Size of the picture once the recipe is applied: the crop, turned.
  function resultPictureSize() {
    if (!isVideo) {
      const width = artwork && artwork.naturalWidth > 0 ? artwork.naturalWidth : 0;
      const height = artwork && artwork.naturalHeight > 0 ? artwork.naturalHeight : 0;
      // A sound without artwork shows nothing to size; the card stands in for
      // it so the frame still reads.
      return width > 0 && height > 0 ? { width, height } : { width: 480, height: 480 };
    }
    const width = media.videoWidth || 0;
    const height = media.videoHeight || 0;
    if (!(width > 0) || !(height > 0)) {
      return null;
    }
    const crop = resultCrop();
    return rotatedSize(crop.width * width, crop.height * height, resultTurns());
  }

  // Same size in the whole pixels the server keeps: the crop truncates each
  // side to an even number, so a fractional crop never shows `198.53 px`.
  function resultPixelSize() {
    if (!isVideo) {
      return resultPictureSize();
    }
    return croppedPictureSize({
      width: media.videoWidth || 0,
      height: media.videoHeight || 0,
      crop: resultCrop(),
      quarterTurns: resultTurns(),
    });
  }

  function paintPreview(target) {
    const context = target.getContext('2d');
    context.setTransform(1, 0, 0, 1, 0, 0);
    context.clearRect(0, 0, target.width, target.height);
    target.style.filter = '';
    if (!isVideo) {
      if (artwork && artwork.naturalWidth > 0) {
        context.drawImage(artwork, 0, 0, target.width, target.height);
      }
      return;
    }
    if (!(media.videoWidth > 0) || !(media.videoHeight > 0)) {
      return;
    }
    const crop = resultCrop();
    const turns = ((resultTurns() % 4) + 4) % 4;
    const flipH = !cropMode && edit.flipH;
    const flipV = !cropMode && edit.flipV;
    const sourceWidth = crop.width * media.videoWidth;
    const sourceHeight = crop.height * media.videoHeight;
    // Buffer pixels per result pixel.
    const scale = target.width / rotatedSize(sourceWidth, sourceHeight, turns).width;
    context.save();
    context.translate(target.width / 2, target.height / 2);
    context.rotate(turns * (Math.PI / 2));
    context.scale(flipH ? -1 : 1, flipV ? -1 : 1);
    context.drawImage(
      media,
      crop.x * media.videoWidth,
      crop.y * media.videoHeight,
      sourceWidth,
      sourceHeight,
      -(sourceWidth * scale) / 2,
      -(sourceHeight * scale) / 2,
      sourceWidth * scale,
      sourceHeight * scale,
    );
    // Source-space transform for the retouches: one unit is one frame pixel,
    // with the frame's top-left corner at the origin.
    context.translate(-(sourceWidth * scale) / 2, -(sourceHeight * scale) / 2);
    context.scale(scale, scale);
    context.translate(-crop.x * media.videoWidth, -crop.y * media.videoHeight);
    if (annotations) {
      annotations.paintInto(context);
    }
    context.restore();
    // The buffer holds the result at one buffer pixel per source pixel when the
    // crop is smaller than the preview, so the filter follows that ratio.
    const cssScale = target.clientWidth > 0 ? target.clientWidth / target.width : 1;
    target.style.filter = annotations ? annotations.filterFor(cssScale) : '';
  }

  const preview = allowDisplayScale
    ? createDisplayPreview({
        stage: frame.stage,
        displayZone,
        frame: () => {
          const size = resultPictureSize();
          return size ? { ...size, scalePercent: displayScale } : null;
        },
        paint: paintPreview,
      })
    : null;
  if (preview) {
    frame.stage.append(preview.node);
    // The picture in the preview follows the playback, like a small overlay.
    const refreshPreview = () => {
      if (previewShown) {
        preview.requestPaint();
      }
    };
    media.addEventListener('timeupdate', refreshPreview);
    media.addEventListener('seeked', refreshPreview);
    // A video is painted for every frame it presents: `timeupdate` alone only
    // repaints it about four times a second, which plays like 4 fps.
    previewFrames = createPreviewFramePump({
      media,
      onFrame: () => preview.requestPaint(),
      isActive: () => previewShown && !destroyed,
    });
    media.addEventListener('play', () => previewFrames.start());
    media.addEventListener('pause', () => previewFrames.stop());
    if (artwork) {
      artwork.addEventListener('load', () => preview.invalidate(), { once: true });
    }
  }

  // --- drawing layer ---
  // The annotations live in the source frame's pixels: the layer is laid over
  // the whole frame inside `.av-inner`, so the CSS crop, rotation and flips
  // carry it exactly like the video. The scale comes from `layoutVideo`.
  let layoutScale = 0;
  let annotations = null;
  // Where the shown part of the frame starts, in source pixels.
  let viewOrigin = { x: 0, y: 0 };
  let geometry = null;

  // Where the shown part of the frame starts in source pixels and how big a
  // source pixel is on the stage. The tools map the pointer through it.
  function annotationView() {
    return { x: viewOrigin.x, y: viewOrigin.y, scale: layoutScale || 1 };
  }

  function layoutVideo() {
    if (!isVideo) {
      return;
    }
    const videoWidth = media.videoWidth || 16;
    const videoHeight = media.videoHeight || 9;
    const crop = !cropMode && edit.crop ? edit.crop : { x: 0, y: 0, width: 1, height: 1 };
    const turns = cropMode ? 0 : edit.rotate / 90;
    const cropWidth = crop.width * videoWidth;
    const cropHeight = crop.height * videoHeight;
    const shown = rotatedSize(cropWidth, cropHeight, turns);
    const area = stageZoom
      ? stageZoom.available()
      : { width: frame.stage.clientWidth - 48, height: frame.stage.clientHeight - 48 };
    const scale = Math.min(area.width / shown.width, area.height / shown.height) * (stageZoom ? stageZoom.zoom() : 1);
    if (!(scale > 0)) {
      return;
    }
    geometry = {
      videoWidth,
      videoHeight,
      crop: { x: crop.x * videoWidth, y: crop.y * videoHeight, width: cropWidth, height: cropHeight },
      turns,
      flipH: !cropMode && edit.flipH,
      flipV: !cropMode && edit.flipV,
      scale,
    };
    layoutScale = scale;
    const full = { width: shown.width * scale, height: shown.height * scale };
    placeVideo(stageZoom ? stageZoom.fit(full) : { x: 0, y: 0, ...full }, true);
  }

  // Shows `view`, a rectangle of the zoomed picture, in the frame. The video
  // element keeps its size and its place while the view pans: only its
  // `object-view-box` changes. A video that moves on screen loses Chromium's
  // hardware overlay, and the composited path looks washed out on a
  // wide-gamut screen.
  function placeVideo(view, resized) {
    if (!geometry) {
      return;
    }
    const { videoWidth, videoHeight, crop, turns, flipH, flipV, scale } = geometry;
    const box = videoViewBox({ crop, turns, flipH, flipV, scale, window: view });
    videoFrame.style.width = `${view.width}px`;
    videoFrame.style.height = `${view.height}px`;
    inner.style.width = `${box.width * scale}px`;
    inner.style.height = `${box.height * scale}px`;
    // Rotation first, then the flips on the rotated picture: the order the
    // server applies them.
    inner.style.transform = `translate(-50%, -50%) scale(${flipH ? -1 : 1}, ${flipV ? -1 : 1}) rotate(${turns * 90}deg)`;
    media.style.width = `${box.width * scale}px`;
    media.style.height = `${box.height * scale}px`;
    const inset = [
      box.y,
      videoWidth - box.x - box.width,
      videoHeight - box.y - box.height,
      box.x,
    ].map((side) => `${Math.max(0, side)}px`);
    media.style.objectViewBox = `inset(${inset.join(' ')})`;
    frameLayer.style.left = `${-box.x * scale}px`;
    frameLayer.style.top = `${-box.y * scale}px`;
    frameLayer.style.width = `${videoWidth * scale}px`;
    frameLayer.style.height = `${videoHeight * scale}px`;
    viewOrigin = { x: box.x, y: box.y };
    if (annotations) {
      if (resized) {
        annotations.layout();
        annotations.applyPreviewFilter();
      } else {
        annotations.place();
      }
    }
    // A pan or zoom happens under a captured pointer without a pointermove:
    // replaying the held gesture keeps the grabbed drawing or crop edge under
    // the cursor. The annotation replay re-dispatches the last screen pointer,
    // so the browser recomputes its local offset after the scale change.
    if (annotations) {
      annotations.replay();
    }
    if (cropOverlay) {
      cropOverlay.replay();
    }
  }

  // Built after the first layout: the layer needs the stage's scale to place
  // its pixels. It is absent for a sound, which has nothing to annotate.
  if (isVideo) {
    layoutVideo();
    annotations = createVideoAnnotations({
      frame,
      host: inner,
      bounds: () => ({ width: media.videoWidth || 16, height: media.videoHeight || 9 }),
      source: () => media,
      view: annotationView,
      objects: () => edit.objects,
      adjust: () => edit.adjust,
      tool: () => tool,
      onTool: (next) => setTool(next),
      onCommit: () => commit(),
      onPanel: () => renderPanel(),
    });
  }

  // A seek shows another frame: a pixel mask has to take its blocks from it.
  media.addEventListener('seeked', () => {
    if (annotations) {
      annotations.paintMasks();
    }
  });

  // --- timeline ---
  const canvas = h('canvas', { class: 'tl-canvas' });
  const track = h('div', { class: 'tl-track' }, canvas);
  const playButton = h('button', { class: 'btn tl-play', type: 'button', title: 'Lire / pause (Espace)', 'aria-label': 'Lire ou mettre en pause', onClick: () => togglePlay() }, icon('play'));
  const clock = h('span', { class: 'tl-clock' });
  const result = h('span', { class: 'tl-result' });
  const zoomButton = h('button', {
    class: 'btn is-quiet tl-zoom',
    type: 'button',
    hidden: true,
    onClick: () => setTimelineView({ start: 0, end: duration }),
  });
  frame.timeline.replaceChildren(
    h(
      'div',
      { class: 'tl-bar' },
      playButton,
      clock,
      h('span', { class: 'spacer' }),
      result,
      zoomButton,
    ),
    track,
  );
  frame.timeline.hidden = false;

  // The historical footer is replaced by the layered timeline. The legacy
  // canvas and track stay detached: the cut tool still works on them.
  //
  // What the stage shows is decided by `montage-playback.js` from the model's
  // playhead alone; this editor only knows how to put one clip on stage
  // (`showClip`) and which clip its tools are editing (`editedClipId`).
  let montageTimeline = null;
  let playback = null;
  let editedClipId = null;
  let showToken = 0;
  // The media summary node, built by `infoPanel` with the panel: a model change
  // can ask for a refresh before the panel exists.
  let infoNode = null;
  // Set once the trim fields exist: a model change that fires while the editor
  // is still being built must not reach them.
  let syncClipRange = () => {};

  // The recipe of the state currently displayed, exactly what the server needs
  // for this clip. The drawing is one PNG of the frame, as for a board edit.
  function currentRecipe() {
    if (annotations && edit.output !== 'audio') {
      return buildRecipe(edit, duration, {
        width: media.videoWidth,
        height: media.videoHeight,
        overlay: annotations.overlay(),
      });
    }
    const recipe = buildRecipe(edit, duration);
    delete recipe.masks;
    delete recipe.overlay;
    delete recipe.adjust;
    return recipe;
  }

  // The clip the tools edit, if one is on stage.
  function displayedClip() {
    return montageTimeline && editedClipId ? findClip(montageTimeline.model, editedClipId) : null;
  }

  // Saves the tools' current state on the clip they edit. An untouched clip
  // keeps `edit: null`, which is what tells the timeline that no montage is
  // needed. A clip removed meanwhile has nothing left to save. The recipe
  // goes through the timeline, which applies the model's placement rules:
  // returns false when the clip would no longer fit, the clip unchanged. An
  // unchanged recipe is not stored again, so putting another clip on stage
  // never redraws the lanes under a drag.
  function saveEditedClip() {
    const clip = displayedClip();
    if (!clip) {
      return true;
    }
    return saveClipEdit({
      timeline: montageTimeline,
      clip,
      recipe: currentRecipe(),
      edit,
    });
  }

  function refuseClipEdit() {
    notify('Ce clip ne tient plus à sa place avec ce réglage : il chevaucherait le clip suivant ou dépasserait la durée du montage.', true);
  }

  // Rebuilds the editor state from a stored `edit` recipe when the clip was
  // edited in another session: the drawing objects cannot be rebuilt from the
  // flattened PNG, but crop, speed, fades and colour adjustments come back.
  function editFromRecipe(recipe, sourceDuration) {
    const base = defaultAvEdit(sourceDuration);
    if (!recipe) {
      return base;
    }
    if (Array.isArray(recipe.segments) && recipe.segments.length > 0) {
      base.segments = normalizeSegments(recipe.segments, sourceDuration);
    }
    base.speed = Number(recipe.speed) || 1;
    base.volume = Number(recipe.volume) || 1;
    base.mute = Boolean(recipe.mute);
    base.fadeIn = Number(recipe.fadeInSec) || 0;
    base.fadeOut = Number(recipe.fadeOutSec) || 0;
    base.reverse = Boolean(recipe.reverse);
    base.crop = recipe.crop ? { ...recipe.crop } : null;
    base.rotate = Number(recipe.rotate) || 0;
    base.flipH = Boolean(recipe.flipH);
    base.flipV = Boolean(recipe.flipV);
    base.output = recipe.output || 'same';
    base.adjust = recipe.adjust ? { ...defaultAdjust(), ...recipe.adjust } : defaultAdjust();
    return base;
  }

  // Files still on their way to the server: their tracks have no clip yet.
  function pendingImportsText() {
    const pending = montageTimeline.pendingImports();
    if (pending === 0) {
      return null;
    }
    return pending > 1 ? `Envoi de ${pending} pistes en cours…` : 'Envoi d’une piste en cours…';
  }

  function setStageEmpty(empty) {
    stageContent.classList.toggle('is-empty', empty);
    emptyNote.hidden = !empty;
    emptyNote.textContent =
      montageTimeline.model.clips.length > 0
        ? 'Aucun clip sous la tête de lecture.'
        : pendingImportsText() || 'La timeline est vide : ajoute un média (clic droit sur la timeline).';
  }

  function sameUrl(left, right) {
    try {
      return new URL(left, location.href).href === new URL(right, location.href).href;
    } catch {
      return left === right;
    }
  }

  // Keeps the undo stack of the clip being left, then forgets the clips the
  // montage no longer has. A deleted current clip has no id to save: its stale
  // map entry is pruned instead of being written back.
  function rememberClipHistory() {
    const clip = displayedClip();
    if (clip) {
      saveClipHistory(
        clipHistories,
        clip.id,
        history,
        historyIndex,
        JSON.stringify(clip.edit ?? null),
      );
    }
    pruneClipHistories(
      clipHistories,
      new Set(montageTimeline.model.clips.map((current) => current.id)),
    );
  }

  // Puts `clip` on stage, or nothing. Called by the playback controller only,
  // whenever the clip under the playhead changes. The tools then edit it.
  //
  // The clip being left keeps the stage, and the tools keep editing it, until
  // the next clip's media has loaded: its history is stored only when the
  // stage actually changes, so a change made during that load stays in it.
  async function showClip(clip) {
    saveEditedClip();
    const token = ++showToken;
    if (!clip) {
      rememberClipHistory();
      editedClipId = null;
      syncClipRange();
      syncResultLine();
      setStageEmpty(true);
      return true;
    }
    const source = findSource(montageTimeline.model, clip.source);
    if (!source) {
      return false;
    }
    try {
      if (!sameUrl(media.currentSrc || media.src, source.mediaUrl)) {
        media.src = source.mediaUrl;
        media.load();
        await loadMetadata(media);
      }
    } catch {
      if (token === showToken) {
        rememberClipHistory();
        editedClipId = null;
        syncClipRange();
        syncResultLine();
        setStageEmpty(true);
        notify('Impossible de lire ce média.', true);
      }
      return false;
    }
    if (token !== showToken || destroyed) {
      return false;
    }
    const loaded = Number(media.duration);
    duration = Number.isFinite(loaded) && loaded > 0 ? loaded : source.durationSec;
    rememberClipHistory();
    editedClipId = clip.id;
    // A recipe changed while the clip was off stage means the cached editor
    // state is stale too: rebuild from the recipe instead of restoring it.
    const recipe = JSON.stringify(clip.edit ?? null);
    const changedElsewhere = clipHistoryRecipeMismatch(clipHistories, clip.id, recipe);
    edit =
      changedElsewhere || !clip.editorState?.edit
        ? editFromRecipe(clip.edit, duration)
        : structuredClone(clip.editorState.edit);
    edit.objects = Array.isArray(edit.objects) ? edit.objects : [];
    edit.adjust = edit.adjust || defaultAdjust();
    // The stack only comes back when the stored current entry still describes
    // this clip; a clip changed elsewhere starts as a new, fresh history.
    const entry = JSON.stringify(edit);
    const taken = takeClipHistory(clipHistories, clip.id, entry);
    const storedHistory = changedElsewhere ? null : taken;
    history = storedHistory ? storedHistory.entries : [entry];
    historyIndex = storedHistory ? storedHistory.index : 0;
    selection = null;
    // The clip's own range bounds the cut tool and labels the trim fields.
    syncClipRange();
    if (cropMode) {
      setCropMode(false, true);
    }
    setStageEmpty(false);
    timelineView = defaultTimelineView(duration);
    layoutVideo();
    if (annotations) {
      annotations.sync();
    }
    renderPanel();
    updateCutControls();
    updateClock();
    paintTimeline(true);
    syncInfoNode();
    syncResultLine();
    frame.refreshHistory();
    // The selected clip is the one the tools edit.
    montageTimeline.markSelected(clip.id);
    return true;
  }

  // A pause the controller did not ask for (a media key, the end of the
  // file) stops the montage playback too.
  let expectedPause = false;
  const player = {
    show: showClip,
    seek: (seconds) => seek(seconds),
    play(clip) {
      ensureGraph();
      if (graph && graph.context.state === 'suspended') {
        graph.context.resume().catch(() => {});
      }
      media.playbackRate = edit.speed * clip.speed;
      // Muted at once when the mix took the sound, not one frame later.
      applyGain();
      if (media.paused) {
        media.play().catch(() => playback.pause());
      }
    },
    pause() {
      if (!media.paused) {
        expectedPause = true;
        media.pause();
      }
    },
    time: () => media.currentTime,
    isEnded: () => media.ended,
    keptFrom: (seconds) => nextKeptTime(edit.segments, seconds),
  };

  // Built right after the timeline (see "mixed preview"): the timeline reports
  // its first changes while it is being built, before the mix exists.
  let montageMix = null;
  // Files opened together start a montage of their own: no board media is
  // placed, each file gets its named lane once uploaded.
  montageTimeline = createTimeline({
    guildId: state.activeGuildId,
    initialSource: initialFiles
      ? null
      : {
          itemId: boardItemId || `edit:${isVideo ? 'video' : 'audio'}`,
          title: title || (isVideo ? 'Vidéo' : 'Son'),
          kind,
          durationSec: duration,
          mediaUrl: src,
        },
    initialFiles,
    // The timeline builds its first clip before the controller exists; the
    // controller syncs once the editor is ready (end of this function).
    onChange: () => {
      // A trim changes the clip on stage without replacing it: its range, its
      // length and the trim fields follow the model.
      syncClipRange();
      syncResultLine();
      syncInfoNode();
      refreshMix();
      if (playback) {
        void playback.refresh();
      }
      onChange();
    },
    // A lane volume, solo or mute is heard at once, without new pieces.
    onGainChange: () => {
      if (montageMix) {
        montageMix.refreshGains();
      }
    },
    // Selecting a clip of this editor's kind brings the playhead into it, so
    // the stage shows, and the tools edit, the clip that was picked. A clip of
    // the other kind keeps its timeline selection (move, cut, delete still
    // apply to it), but the stage and the tools do not change: they edit the
    // displayed media.
    onSelect: (clip) => {
      if (!clip) {
        return;
      }
      if (notifyOtherKindClip({ clip, kind, notify })) {
        return;
      }
      if (playback) {
        void playback.select(clip.id);
      }
    },
    onSeek: (time) => {
      if (playback) {
        void playback.seek(time);
      }
    },
    onTogglePlay: () => togglePlay(),
  });
  frame.timeline.replaceChildren(montageTimeline.element);
  frame.node.classList.add('has-layered-timeline');

  // --- mixed preview ---
  // The media element plays one clip at a time. The mix decodes the sources
  // the clips use and plays every lane at once; it takes the playback when
  // the sound comes from more than that one element: clips on several lanes,
  // or on a lane of the other family (a sound under a video). A montage of
  // sounds only is decoded anyway: its clips get their waveform.
  const AudioContextClass = window.AudioContext || window.webkitAudioContext;
  montageMix = AudioContextClass
    ? createMontageMix({
        montage: montageTimeline.model,
        createContext: () => new AudioContextClass(),
        load: loadMixSource,
        masterGain: () => previewVolume(state.activeGuildId),
        onPeaks: (sourceId, peaks) => montageTimeline.setSourcePeaks(sourceId, peaks),
        onUnavailable: () =>
          notify('Ce montage est trop long pour l’aperçu mixé : seul le média affiché est entendu.', true),
      })
    : null;

  // The board media's bytes are already here; the other sources are read from
  // their URL (a local file's object URL, or a signed board URL).
  async function loadMixSource(source, context) {
    let bytes;
    if (blob && boardItemId && source.itemId === boardItemId) {
      bytes = await blob.arrayBuffer();
    } else {
      const response = await fetch(source.mediaUrl);
      if (!response.ok) {
        throw new Error(`HTTP ${response.status}`);
      }
      bytes = await response.arrayBuffer();
    }
    return context.decodeAudioData(bytes);
  }

  function mixWanted() {
    const lanes = new Set();
    for (const clip of montageTimeline.model.clips) {
      if (clip.track !== kind) {
        return true;
      }
      lanes.add(clip.layer);
    }
    return lanes.size > 1;
  }

  function soundsOnly() {
    const model = montageTimeline.model;
    return model.clips.every((clip) => {
      const source = findSource(model, clip.source);
      return source && source.kind === 'audio';
    });
  }

  // Decodes what a model change added. Once the mix is ready during playback,
  // the next sync hands the sound over to it.
  function refreshMix() {
    if (!montageMix || destroyed || !(mixWanted() || soundsOnly())) {
      return;
    }
    const wasReady = montageMix.ready();
    montageMix
      .prepare()
      .then(() => {
        if (!wasReady && montageMix.ready() && playback && playback.isPlaying() && !destroyed) {
          void playback.refresh();
        }
      })
      .catch(() => {});
  }

  // What the playback sees of the mix: it only plays while it is wanted.
  const playbackMix = montageMix && {
    play(projectSec) {
      if (!mixWanted()) {
        montageMix.stop();
        return false;
      }
      return montageMix.play(projectSec);
    },
    stop: () => montageMix.stop(),
    time: () => montageMix.time(),
    running: () => montageMix.running(),
  };

  // The visible slice of the media. Wheel + Ctrl zooms around the pointer;
  // without zoom it is the whole media, exactly as before.
  let timelineView = defaultTimelineView(duration);
  // The held gesture remembers the pointer, not the track rectangle: the view
  // can scroll or zoom under the pointer while the edge is held.
  let timelineDrag = null;
  const timelineSpan = () => Math.max(1e-6, timelineView.end - timelineView.start);
  const timeToX = (time, width) => ((time - timelineView.start) / timelineSpan()) * width;
  const xToTime = (x, width) => clamp(timelineView.start + (x / width) * timelineSpan(), 0, duration);

  function syncZoomButton() {
    const factor = timelineZoomFactor(timelineView, duration);
    const zoomed = factor > 1.0001;
    zoomButton.hidden = !zoomed;
    const label = factor < 10 ? factor.toFixed(1).replace('.', ',') : String(Math.round(factor));
    zoomButton.textContent = `×${label}`;
    zoomButton.title = 'Afficher toute la frise (double-clic)';
    zoomButton.setAttribute('aria-label', `Frise zoomée ×${label}. Cliquer pour afficher toute la frise.`);
  }

  function setTimelineView(next) {
    const clamped = clampTimelineView(next, duration);
    if (Math.abs(clamped.start - timelineView.start) < 1e-4 && Math.abs(clamped.end - timelineView.end) < 1e-4) {
      return;
    }
    timelineView = clamped;
    syncZoomButton();
    replayTimelineDrag();
    paintTimeline(true);
  }
  syncZoomButton();

  // Replays the held gesture with the last pointer position, against the
  // track's current rectangle. Called for every frame the timeline scrolls or
  // zooms under the pointer, and after a layout change.
  function applyTimelineDrag() {
    if (!timelineDrag || !timelineDrag.moved) {
      return;
    }
    const box = track.getBoundingClientRect();
    if (!(box.width > 0)) {
      return;
    }
    const x = clamp(timelineDrag.clientX - box.left, 0, box.width);
    const time = xToTime(x, box.width);
    const target = timelineDrag.target;
    if (target.kind === 'edge') {
      const segments = edit.segments;
      const segment = segments[target.index];
      if (target.side === 0) {
        const floor = target.index > 0 ? segments[target.index - 1][1] : 0;
        segment[0] = clamp(time, floor, segment[1] - MIN_KEEP_SEC);
      } else {
        const ceiling = target.index < segments.length - 1 ? segments[target.index + 1][0] : duration;
        segment[1] = clamp(time, segment[0] + MIN_KEEP_SEC, ceiling);
      }
      seek(segment[target.side]);
    } else if (target.kind === 'selection') {
      const other = selection[1 - target.side];
      selection = target.side === 0 ? [Math.min(time, other - 0.02), other] : [other, Math.max(time, other + 0.02)];
      updateCutControls();
      seek(time);
    } else {
      selection = [Math.min(timelineDrag.startTime, time), Math.max(timelineDrag.startTime, time)];
      updateCutControls();
      seek(time);
    }
  }

  function replayTimelineDrag() {
    applyTimelineDrag();
  }

  // The track is a canvas: its colours are the tokens of the active theme, so
  // the light board gets a light track instead of the dark canvas literals.
  let palette = null;
  let paletteTheme = null;
  function timelinePalette(theme) {
    if (palette && paletteTheme === theme) {
      return palette;
    }
    const style = getComputedStyle(track);
    const read = (name) => style.getPropertyValue(name).trim();
    palette = {
      background: read('--tl-bg'),
      wave: read('--tl-wave'),
      removed: read('--tl-removed'),
      hatch: read('--tl-removed-hatch'),
      edge: read('--tl-edge'),
      grip: read('--tl-edge-grip'),
      selection: read('--tl-selection'),
      selectionEdge: read('--tl-selection-edge'),
      head: read('--tl-head'),
    };
    paletteTheme = theme;
    return palette;
  }

  function paintTimeline(force) {
    const width = track.clientWidth;
    if (!width) {
      return;
    }
    // The theme is part of the key: a theme switch changes the tokens without
    // re-rendering the view, so the track has to repaint itself.
    const theme = document.documentElement.dataset.theme || 'dark';
    const key = [width, theme, timelineView.start.toFixed(3), timelineView.end.toFixed(3), media.currentTime.toFixed(3), JSON.stringify(edit.segments), JSON.stringify(selection), strip ? strip.dataset.done : 0].join('|');
    if (!force && key === lastPaintKey) {
      return;
    }
    lastPaintKey = key;
    const colors = timelinePalette(theme);
    const ratio = Math.min(window.devicePixelRatio || 1, 2);
    if (canvas.width !== Math.round(width * ratio)) {
      canvas.width = Math.round(width * ratio);
      canvas.height = Math.round(TRACK_HEIGHT * ratio);
    }
    const context = canvas.getContext('2d');
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.clearRect(0, 0, width, TRACK_HEIGHT);
    context.fillStyle = colors.background;
    context.fillRect(0, 0, width, TRACK_HEIGHT);

    const waveTop = isVideo ? STRIP_HEIGHT : 0;
    const waveHeight = TRACK_HEIGHT - waveTop;
    if (isVideo && strip && duration > 0) {
      // Only the visible slice of the thumbnails, stretched over the track.
      const from = (timelineView.start / duration) * strip.width;
      const span = ((timelineView.end - timelineView.start) / duration) * strip.width;
      context.drawImage(strip, from, 0, span, strip.height, 0, 0, width, STRIP_HEIGHT);
    }
    const middle = waveTop + waveHeight / 2;
    context.fillStyle = colors.wave;
    context.fillRect(0, middle - 0.5, width, 1);

    // What was removed is darkened and hatched.
    for (const [start, end] of removedRanges(edit.segments, duration)) {
      const left = Math.max(0, timeToX(start, width));
      const right = Math.min(width, timeToX(end, width));
      if (!(right > left)) {
        continue;
      }
      context.fillStyle = colors.removed;
      context.fillRect(left, 0, right - left, TRACK_HEIGHT);
      context.save();
      context.beginPath();
      context.rect(left, 0, right - left, TRACK_HEIGHT);
      context.clip();
      context.strokeStyle = colors.hatch;
      context.lineWidth = 1;
      for (let x = left - TRACK_HEIGHT; x < right; x += 9) {
        context.beginPath();
        context.moveTo(x, TRACK_HEIGHT);
        context.lineTo(x + TRACK_HEIGHT, 0);
        context.stroke();
      }
      context.restore();
    }

    // Edges of what is kept: the trim handles. A handle outside the window is
    // not drawn at the border: it would look grabable where it is not.
    for (const [start, end] of edit.segments) {
      for (const time of [start, end]) {
        const raw = timeToX(time, width);
        if (raw < -GRAB || raw > width + GRAB) {
          continue;
        }
        const x = clamp(raw, 2, width - 2);
        context.fillStyle = colors.edge;
        context.fillRect(x - 2, 0, 4, TRACK_HEIGHT);
        context.fillStyle = colors.grip;
        context.fillRect(x - 0.5, TRACK_HEIGHT / 2 - 9, 1, 18);
      }
    }

    if (selection) {
      const leftRaw = timeToX(selection[0], width);
      const rightRaw = timeToX(selection[1], width);
      const left = Math.max(0, leftRaw);
      const right = Math.min(width, rightRaw);
      if (right > left) {
        context.fillStyle = colors.selection;
        context.fillRect(left, 0, right - left, TRACK_HEIGHT);
      }
      context.fillStyle = colors.selectionEdge;
      if (leftRaw >= 0 && leftRaw <= width) {
        context.fillRect(leftRaw - 1, 0, 2, TRACK_HEIGHT);
      }
      if (rightRaw >= 0 && rightRaw <= width) {
        context.fillRect(rightRaw - 1, 0, 2, TRACK_HEIGHT);
      }
    }

    const head = timeToX(media.currentTime, width);
    if (head >= -6 && head <= width + 6) {
      context.fillStyle = colors.head;
      context.fillRect(head - 1, 0, 2, TRACK_HEIGHT);
      context.beginPath();
      context.moveTo(head - 6, 0);
      context.lineTo(head + 6, 0);
      context.lineTo(head, 8);
      context.closePath();
      context.fill();
    }
  }

  // Thumbnails along the timeline, read from a second, hidden video.
  async function buildStrip() {
    const probe = h('video', { src, muted: true, preload: 'auto', playsinline: true });
    await loadMetadata(probe);
    const width = Math.max(320, track.clientWidth);
    const tileHeight = STRIP_HEIGHT * 2;
    const tileWidth = Math.max(8, Math.round((tileHeight * (probe.videoWidth || 16)) / (probe.videoHeight || 9)));
    const count = clamp(Math.ceil((width * 2) / tileWidth), 4, 40);
    const tiles = document.createElement('canvas');
    tiles.width = count * tileWidth;
    tiles.height = tileHeight;
    tiles.dataset.done = '0';
    const context = tiles.getContext('2d');
    strip = tiles;
    for (let index = 0; index < count; index += 1) {
      if (destroyed) {
        break;
      }
      await new Promise((resolve) => {
        const timer = setTimeout(resolve, 2000);
        probe.addEventListener('seeked', () => { clearTimeout(timer); resolve(); }, { once: true });
        probe.currentTime = Math.min(duration - 0.05, ((index + 0.5) / count) * duration);
      });
      try {
        context.drawImage(probe, index * tileWidth, 0, tileWidth, tileHeight);
      } catch {
        break;
      }
      tiles.dataset.done = String(index + 1);
      paintTimeline();
    }
    probe.removeAttribute('src');
    probe.load();
  }

  // --- playback preview ---
  function applyGain() {
    const outTime = sourceToOutputTime(edit.segments, edit.speed, media.currentTime);
    const fades = fadeGain(outTime, outputDuration(edit.segments, edit.speed), edit.fadeIn, edit.fadeOut);
    // While the mix plays every lane, the media element only shows the picture.
    const silent = edit.mute || edit.output === 'gif' || Boolean(montageMix && montageMix.running());
    const level = silent ? 0 : edit.volume * fades * previewVolume(state.activeGuildId);
    if (graph) {
      graph.gain.gain.value = level;
    } else {
      media.volume = clamp(level, 0, 1);
    }
  }

  // Volume above 100 % needs a gain node; it only works on bytes read by the
  // board itself (an object URL), never on a remote URL.
  function ensureGraph() {
    if (graph || !blob) {
      return;
    }
    const Context = window.AudioContext || window.webkitAudioContext;
    if (!Context) {
      return;
    }
    try {
      const context = new Context();
      const gain = context.createGain();
      context.createMediaElementSource(media).connect(gain);
      gain.connect(context.destination);
      media.volume = 1;
      graph = { context, gain };
    } catch {
      graph = null;
    }
  }

  function seek(time) {
    const at = clamp(time, 0, Math.max(0, duration - 0.01));
    media.currentTime = at;
    // A seek outside the zoomed window brings the window back on the playhead,
    // so the head never disappears from the track.
    if (timelineZoomFactor(timelineView, duration) > 1.0001) {
      setTimelineView(revealTimelineTime(timelineView, duration, at));
    }
  }

  // Runs on every playback update: the icons only change with the state.
  let shownPlaying = null;
  function setPlayIcon(playing) {
    if (playing === shownPlaying) {
      return;
    }
    shownPlaying = playing;
    playButton.replaceChildren(icon(playing ? 'pause' : 'play'));
    montageTimeline.setPlaying(playing);
  }

  function togglePlay() {
    void playback.toggle();
  }
  media.addEventListener('pause', () => {
    if (expectedPause) {
      expectedPause = false;
    } else if (playback.isPlaying() && !media.ended) {
      playback.pause();
    }
  });

  function updateClock() {
    clock.textContent = `${formatClock(media.currentTime)} / ${formatClock(duration)}`;
  }

  function tick() {
    if (destroyed) {
      return;
    }
    void playback.tick();
    // Without `requestVideoFrameCallback` the animation loop redraws the
    // preview while it plays.
    if (isVideo && preview && previewShown && !media.paused && !previewFrames.supported) {
      preview.requestPaint();
    }
    // A pixel mask takes its colours from the frame on screen.
    if (annotations && !media.paused) {
      annotations.paintMasks();
    }
    applyGain();
    updateClock();
    // While playing in a zoomed window, the playhead stays visible instead of
    // sliding out of the slice.
    if (!media.paused && timelineZoomFactor(timelineView, duration) > 1.0001) {
      setTimelineView(revealTimelineTime(timelineView, duration, media.currentTime));
    }
    paintTimeline();
    requestAnimationFrame(tick);
  }

  // --- history ---
  // What the media summary and the result line report: the source range the
  // clip on stage keeps and the length its edit leaves, or the whole source
  // when no clip is shown (the editor's behaviour before the montage).
  function displayedDurations() {
    const clip = displayedClip();
    if (!clip) {
      return { source: duration, result: outputDuration(edit.segments, edit.speed) };
    }
    return { source: clipKeptDuration(clip), result: clipResultDuration(clip) };
  }

  // "Durée : 0:02,6", or the rendered length when the edit changes it. With a
  // clip, the comparison uses the range it keeps, never the source's length.
  function syncResultLine() {
    const summary = displayedDurations();
    const sourceClock = formatClock(summary.source);
    const resultClock = formatClock(summary.result);
    result.textContent =
      sourceClock === resultClock
        ? `Durée\u00A0: ${sourceClock}`
        : `Résultat\u00A0: ${resultClock} (au lieu de ${sourceClock})`;
  }

  function afterChange() {
    // The tools edit the clip on stage: keep its recipe in sync so the
    // layered timeline exports the per-clip state.
    saveEditedClip();
    media.playbackRate = edit.speed;
    syncResultLine();
    layoutVideo();
    updateCutControls();
    paintTimeline(true);
    // A crop or a rotation changes the size the overlay will size, and the
    // chosen scale follows it.
    if (preview) {
      preview.invalidate();
    }
    frame.refreshHistory();
    if (onChange) {
      onChange();
    }
    syncInfoNode();
  }

  function commit() {
    edit.segments = normalizeSegments(edit.segments, duration);
    const saved = JSON.stringify(edit);
    if (saved !== history[historyIndex]) {
      // A change the montage cannot hold (a slower speed running into the next
      // clip) is undone at once rather than left for the server to refuse.
      if (!saveEditedClip()) {
        refuseClipEdit();
        restore(historyIndex);
        return;
      }
      history = history.slice(0, historyIndex + 1);
      history.push(saved);
      historyIndex = history.length - 1;
    }
    afterChange();
  }

  function restore(index) {
    const previous = historyIndex;
    historyIndex = index;
    edit = JSON.parse(history[index]);
    // Undo and redo obey the same placement rules: a clip moved since may no
    // longer leave room for the restored length.
    if (!saveEditedClip()) {
      refuseClipEdit();
      historyIndex = previous;
      edit = JSON.parse(history[previous]);
    }
    selection = null;
    setCropMode(false, true);
    if (annotations) {
      annotations.sync();
    }
    renderPanel();
    // Undo while the crop tool is open: the box is rebuilt on the restored
    // crop rather than left on a frame that no longer exists.
    if (tool === 'crop') {
      setCropMode(true, true);
    }
    afterChange();
  }

  // --- cutting ---
  const startField = h('input', { class: 'field tl-time', inputmode: 'decimal', 'aria-label': 'Début de la sélection', onChange: () => typedSelection() });
  const endField = h('input', { class: 'field tl-time', inputmode: 'decimal', 'aria-label': 'Fin de la sélection', onChange: () => typedSelection() });
  // The placeholders follow the clip on stage: its kept range, refreshed when
  // the clip changes and after a trim. They are not frozen at creation.
  syncClipRange = () => {
    const placeholders = clipRangePlaceholders(displayedClip(), duration);
    startField.placeholder = placeholders.start;
    endField.placeholder = placeholders.end;
  };
  syncClipRange();
  const keepButton = h('button', { class: 'btn is-primary', type: 'button', title: 'Ne garder que la sélection (Entrée)', onClick: () => keepSelection() }, icon('crop'), 'Garder la sélection');
  const cutButton = h('button', { class: 'btn', type: 'button', title: 'Retirer la sélection (Suppr)', onClick: () => cutSelection() }, icon('scissors'), 'Supprimer la sélection');
  const resetCutButton = h('button', { class: 'btn is-quiet', type: 'button', onClick: () => { edit.segments = [[0, duration]]; selection = null; commit(); } }, 'Tout rétablir');

  function setSelection(next) {
    if (next) {
      const clamped = clampSelectionToRange(next, selectionRange(displayedClip(), duration));
      selection = clamped && clamped[1] - clamped[0] >= 0.02 ? clamped : null;
    } else {
      selection = null;
    }
    updateCutControls();
    paintTimeline(true);
  }

  function updateCutControls() {
    if (document.activeElement !== startField) {
      startField.value = selection ? formatClock(selection[0]) : '';
    }
    if (document.activeElement !== endField) {
      endField.value = selection ? formatClock(selection[1]) : '';
    }
    keepButton.disabled = !selection;
    cutButton.disabled = !selection;
    resetCutButton.disabled = isWhole(edit.segments, duration);
  }

  function typedSelection() {
    const start = parseClock(startField.value);
    const end = parseClock(endField.value);
    const from = start === null ? (selection ? selection[0] : 0) : start;
    const to = end === null ? (selection ? selection[1] : duration) : end;
    setSelection([from, to]);
    // The fields show what was understood.
    startField.value = selection ? formatClock(selection[0]) : '';
    endField.value = selection ? formatClock(selection[1]) : '';
  }

  function keepSelection() {
    if (!selection) {
      return;
    }
    const kept = keepRange(edit.segments, selection[0], selection[1]);
    if (keptDuration(kept) < MIN_KEEP_SEC) {
      frame.setStatus('Cette sélection ne garde rien.');
      return;
    }
    edit.segments = kept;
    seek(selection[0]);
    selection = null;
    commit();
  }

  function cutSelection() {
    if (!selection) {
      return;
    }
    const kept = cutRange(edit.segments, selection[0], selection[1]);
    if (keptDuration(kept) < MIN_KEEP_SEC) {
      frame.setStatus('Il faut garder au moins un passage.');
      return;
    }
    edit.segments = kept;
    selection = null;
    commit();
  }

  // Marks the start or the end of the selection at the playhead.
  function markSelection(side) {
    const time = media.currentTime;
    if (side === 'start') {
      setSelection([time, selection && selection[1] > time ? selection[1] : duration]);
    } else {
      setSelection([selection && selection[0] < time ? selection[0] : 0, time]);
    }
  }

  // --- timeline pointer: trim handles, selection, seek ---
  // The screen x of a handle, but only when it is (nearly) in the window.
  function visibleHandle(time, width) {
    const x = timeToX(time, width);
    return x >= -GRAB && x <= width + GRAB ? clamp(x, 2, width - 2) : null;
  }

  function grabTarget(x, width) {
    if (selection) {
      const left = visibleHandle(selection[0], width);
      const right = visibleHandle(selection[1], width);
      if (left !== null && Math.abs(x - left) <= GRAB) {
        return { kind: 'selection', side: 0 };
      }
      if (right !== null && Math.abs(x - right) <= GRAB) {
        return { kind: 'selection', side: 1 };
      }
    }
    let best = null;
    edit.segments.forEach(([start, end], index) => {
      for (const [side, time] of [[0, start], [1, end]]) {
        const handle = visibleHandle(time, width);
        if (handle === null) {
          continue;
        }
        const distance = Math.abs(x - handle);
        if (distance <= GRAB && (!best || distance < best.distance)) {
          best = { kind: 'edge', index, side, distance };
        }
      }
    });
    return best || { kind: 'free' };
  }

  track.addEventListener('pointerdown', (event) => {
    if (event.button !== 0) {
      return;
    }
    event.preventDefault();
    frame.node.focus();
    const box = track.getBoundingClientRect();
    const startX = event.clientX - box.left;
    timelineDrag = {
      target: grabTarget(startX, box.width),
      startTime: xToTime(startX, box.width),
      startClientX: event.clientX,
      clientX: event.clientX,
      moved: false,
    };
    track.setPointerCapture(event.pointerId);
    const move = (moveEvent) => {
      if (!timelineDrag) {
        return;
      }
      timelineDrag.clientX = moveEvent.clientX;
      if (!timelineDrag.moved) {
        if (Math.abs(moveEvent.clientX - timelineDrag.startClientX) < DRAG_START) {
          return;
        }
        timelineDrag.moved = true;
      }
      applyTimelineDrag();
      paintTimeline(true);
    };
    const up = () => {
      track.removeEventListener('pointermove', move);
      track.removeEventListener('pointerup', up);
      track.removeEventListener('pointercancel', up);
      const finished = timelineDrag;
      timelineDrag = null;
      if (!finished) {
        return;
      }
      if (!finished.moved) {
        // A plain click moves the playhead and drops the selection.
        seek(finished.startTime);
        setSelection(null);
        return;
      }
      if (finished.target.kind === 'edge') {
        commit();
      } else {
        setSelection(selection);
      }
    };
    track.addEventListener('pointermove', move);
    track.addEventListener('pointerup', up);
    track.addEventListener('pointercancel', up);
  });

  track.addEventListener('pointermove', (event) => {
    if (event.buttons) {
      return;
    }
    const box = track.getBoundingClientRect();
    track.style.cursor = grabTarget(event.clientX - box.left, box.width).kind === 'free' ? 'text' : 'ew-resize';
  });

  // Ctrl + molette zoome la frise autour du pointeur. Une fois zoomée, la
  // molette sans Ctrl la fait défiler au lieu de faire défiler la page.
  track.addEventListener('wheel', (event) => {
    const box = track.getBoundingClientRect();
    if (!(event.ctrlKey || event.metaKey)) {
      if (timelineZoomFactor(timelineView, duration) <= 1.0001) {
        return;
      }
      event.preventDefault();
      const unit = event.deltaMode === 1 ? 40 : event.deltaMode === 2 ? 800 : 1;
      const pixels = (Math.abs(event.deltaX) > Math.abs(event.deltaY) ? event.deltaX : event.deltaY) * unit;
      setTimelineView(panTimelineView(timelineView, duration, (pixels / Math.max(1, box.width)) * timelineSpan()));
      return;
    }
    event.preventDefault();
    const anchor = xToTime(clamp(event.clientX - box.left, 0, box.width), box.width);
    setTimelineView(zoomTimelineView(timelineView, duration, anchor, wheelZoomFactor(event.deltaY, event.deltaMode)));
  }, { passive: false });

  // Double-clic : retour à la frise entière, le geste naturel pour dézoomer.
  track.addEventListener('dblclick', () => setTimelineView({ start: 0, end: duration }));

  // Molette maintenue : la frise suit le pointeur, la fenêtre remonte donc le
  // temps quand on tire vers la droite. Sans zoom, il n'y a rien à déplacer ;
  // le clique molette reste malgré tout neutralisé.
  const timelinePan = createMiddlePan(track, (dx) => {
    setTimelineView(panTimelineByDrag(timelineView, duration, dx, track.clientWidth));
  }, {
    canStart: () => timelineZoomFactor(timelineView, duration) > 1.0001,
  });

  // --- video crop ---
  function cropAspect() {
    return (CROP_RATIOS.find((entry) => entry.id === cropRatio) || CROP_RATIOS[0]).ratio;
  }

  function storeCrop(rect) {
    const width = media.videoWidth;
    const height = media.videoHeight;
    const crop = { x: rect.x / width, y: rect.y / height, width: rect.width / width, height: rect.height / height };
    edit.crop = crop.width >= 0.999 && crop.height >= 0.999 ? null : crop;
  }

  function setCropMode(on, quiet) {
    cropMode = Boolean(on) && isVideo;
    if (cropOverlay) {
      cropOverlay.remove();
      cropOverlay = null;
    }
    // The crop box sits over the frame: the drawing steps aside while it is
    // open, and comes back with the crop applied.
    if (annotations) {
      annotations.setEnabled(picture() && !cropMode);
      annotations.setInteractive(layerInteractive());
    }
    layoutVideo();
    if (cropMode) {
      const width = media.videoWidth;
      const height = media.videoHeight;
      cropOverlay = createCropOverlay({
        host: frameLayer,
        bounds: () => ({ width, height }),
        aspect: cropAspect,
        onChange: () => {},
        onCommit: (rect) => { storeCrop(rect); commit(); },
      });
      cropOverlay.set(
        edit.crop
          ? { x: edit.crop.x * width, y: edit.crop.y * height, width: edit.crop.width * width, height: edit.crop.height * height }
          : centeredCrop(cropAspect(), width, height),
      );
    }
    if (!quiet) {
      renderPanel();
    }
  }

  // With one mirror active, a rotation as seen on screen is the opposite
  // rotation of the picture before the mirror.
  function rotateView(direction) {
    const mirrored = edit.flipH !== edit.flipV;
    edit.rotate = (((edit.rotate + (mirrored ? -direction : direction) * 90) % 360) + 360) % 360;
    commit();
  }

  // --- panel ---
  // One tool, one panel: the rail picks the tool, the panel shows what that
  // tool needs and nothing else. Three things stay outside the rule, and each
  // lives outside the panel: the inspector of a selected object replaces the
  // Sélection panel, the timeline stays whole, and the export format sits in
  // the top bar where it is reachable whatever the panel shows.
  const mediaType = () => (isVideo ? 'video' : 'audio');
  const picture = () => isVideo && edit.output !== 'audio';
  // Tools that work on the picture, and so own the pointer over the frame.
  const LAYER_TOOLS = new Set(['select', 'draw', 'shape', 'text', 'emoji', 'blur', 'adjust']);
  const railOptions = () => ({ allowDisplayScale: Boolean(preview), output: edit.output, hasArtwork: Boolean(artworkUrl) });
  const layerInteractive = () => Boolean(annotations) && picture() && !cropMode && LAYER_TOOLS.has(tool);

  // An update can remove the active tool (the output becomes a sound, the
  // display preview goes away): fall back to the first tool that remains.
  function ensureTool() {
    const groups = railGroups(mediaType(), railOptions());
    if (groups.some((group) => group.some((entry) => entry.id === tool))) {
      return;
    }
    if (tool === 'crop') {
      setCropMode(false, true);
    }
    tool = groups.some((group) => group.some((entry) => entry.id === 'select')) ? 'select' : 'trim';
    if (annotations) {
      annotations.refresh();
    }
  }

  function setTool(next) {
    if (next === tool) {
      return;
    }
    if (tool === 'crop') {
      setCropMode(false, true);
    }
    tool = next;
    if (tool === 'crop') {
      setCropMode(true, true);
    }
    if (annotations) {
      annotations.refresh();
    }
    renderPanel();
  }

  let railKey = '';
  function renderRail() {
    const groups = railGroups(mediaType(), railOptions());
    const key = `${groups.map((group) => group.map((entry) => entry.id).join(' ')).join('|')}#${tool}`;
    if (key === railKey) {
      return;
    }
    railKey = key;
    // The rail is rebuilt when its groups change: keep the scroll position so
    // a panel rebuilt by a change of tool does not jump.
    const scroll = frame.rail.scrollTop;
    const rail = [];
    for (const group of groups) {
      if (rail.length) {
        rail.push(h('div', { class: 'tool-sep', role: 'separator' }));
      }
      rail.push(
        ...group.map(({ id, label, glyph }) =>
          h('button', { class: `tool${tool === id ? ' is-active' : ''}`, type: 'button', 'aria-pressed': String(tool === id), onClick: () => setTool(id) }, icon(glyph), h('span', null, label)),
        ),
      );
    }
    frame.rail.replaceChildren(...rail);
    frame.rail.hidden = false;
    frame.rail.scrollTop = scroll;
  }

  // --- media summary ---
  // What is being edited, at the bottom of the panel: the file, its weight, its
  // length and the size of its picture. It belongs to the media, not to the
  // open tool, so it stays outside the tool sections and follows the recipe.
  function sourceName() {
    if (blob && blob.name) {
      return blob.name;
    }
    const raw = String(src || '');
    if (!raw || raw.startsWith('data:') || raw.startsWith('blob:')) {
      return '';
    }
    try {
      const url = new URL(raw, location.href);
      return decodeURIComponent(url.pathname.split('/').filter(Boolean).pop() || '');
    } catch {
      return '';
    }
  }

  function mediaFacts() {
    const result = resultPixelSize();
    const summary = displayedDurations();
    return mediaInfoFacts({
      name: sourceName(),
      mime: blob ? blob.type : '',
      bytes: blob && blob.size > 0 ? blob.size : 0,
      kind: mediaType(),
      duration: summary.source,
      resultDuration: summary.result,
      width: isVideo ? media.videoWidth || 0 : 0,
      height: isVideo ? media.videoHeight || 0 : 0,
      resultWidth: result ? result.width : 0,
      resultHeight: result ? result.height : 0,
      hasArtwork: Boolean(artwork && artwork.naturalWidth > 0),
      artworkWidth: artwork ? artwork.naturalWidth : 0,
      artworkHeight: artwork ? artwork.naturalHeight : 0,
    });
  }

  function syncInfoNode() {
    if (!infoNode) {
      return;
    }
    const rows = mediaFacts();
    infoNode.hidden = rows.length === 0;
    infoNode.replaceChildren(h('h3', null, 'Le média'), facts(rows));
  }

  function infoPanel() {
    infoNode = h('section', { class: 'editor-info', 'aria-label': 'Le média' });
    syncInfoNode();
    return infoNode;
  }

  function trimSection() {
    return section(
      'Découper',
      h('p', { class: 'meta' }, toolHint('trim', mediaType())),
      h(
        'div',
        { class: 'editor-times' },
        startField,
        h('span', { class: 'editor-times-arrow', 'aria-hidden': 'true' }, '→'),
        endField,
      ),
      h(
        'div',
        { class: 'editor-pair' },
        h('button', { class: 'btn', type: 'button', title: 'La sélection commence à la tête de lecture (I)', onClick: () => markSelection('start') }, 'Début ici'),
        h('button', { class: 'btn', type: 'button', title: 'La sélection finit à la tête de lecture (O)', onClick: () => markSelection('end') }, 'Fin ici'),
      ),
      h('div', { class: 'editor-stack' }, keepButton, cutButton),
      resetCutButton,
    );
  }

  function speedSection() {
    return section(
      'Vitesse',
      choices(SPEEDS.map((speed) => [speed, formatSpeed(speed)]), edit.speed, setSpeed, 'Vitesse de lecture', 'is-grid-3'),
      speedField(),
      toggle('Lire à l’envers', edit.reverse, (reverse) => { edit.reverse = reverse; commit(); renderPanel(); }),
      edit.reverse ? h('p', { class: 'meta' }, 'L’aperçu reste à l’endroit\u00A0; le résultat sera inversé.') : null,
    );
  }

  function soundSection() {
    if (!isVideo) {
      return section(
        'Son',
        slider({ label: 'Volume', min: 0, max: 300, step: 5, value: Math.round(edit.volume * 100), defaultValue: DEFAULT_VOLUME_PERCENT, format: (value) => `${value}\u00A0%`, onInput: (value) => { edit.volume = value / 100; }, onCommit: commit }),
        slider({ label: 'Fondu d’entrée', min: 0, max: 5, step: 0.1, value: edit.fadeIn, defaultValue: 0, format: (value) => `${value.toFixed(1).replace('.', ',')}\u00A0s`, onInput: (value) => { edit.fadeIn = value; }, onCommit: commit }),
        slider({ label: 'Fondu de sortie', min: 0, max: 5, step: 0.1, value: edit.fadeOut, defaultValue: 0, format: (value) => `${value.toFixed(1).replace('.', ',')}\u00A0s`, onInput: (value) => { edit.fadeOut = value; }, onCommit: commit }),
      );
    }
    // A GIF has no sound: the format drops it, so the closed panel says so.
    if (edit.output === 'gif') {
      return section('Son', h('p', { class: 'meta' }, 'Un GIF n’a pas de son.'));
    }
    return section(
      'Son',
      toggle('Retirer le son', edit.mute, (mute) => { edit.mute = mute; commit(); renderPanel(); }),
      edit.mute
        ? null
        : [
            slider({ label: 'Volume', min: 0, max: 300, step: 5, value: Math.round(edit.volume * 100), defaultValue: DEFAULT_VOLUME_PERCENT, format: (value) => `${value}\u00A0%`, onInput: (value) => { edit.volume = value / 100; }, onCommit: commit }),
            slider({ label: 'Fondu d’entrée', min: 0, max: 5, step: 0.1, value: edit.fadeIn, defaultValue: 0, format: (value) => `${value.toFixed(1).replace('.', ',')}\u00A0s`, onInput: (value) => { edit.fadeIn = value; }, onCommit: commit }),
            slider({ label: 'Fondu de sortie', min: 0, max: 5, step: 0.1, value: edit.fadeOut, defaultValue: 0, format: (value) => `${value.toFixed(1).replace('.', ',')}\u00A0s`, onInput: (value) => { edit.fadeOut = value; }, onCommit: commit }),
          ],
    );
  }

  function cropSection() {
    return section(
      'Recadrer et pivoter',
      h('p', { class: 'meta' }, toolHint('crop', 'video')),
      choices(CROP_RATIOS.map((entry) => [entry.id, entry.label]), cropRatio, (id) => {
        cropRatio = id;
        storeCrop(centeredCrop(cropAspect(), media.videoWidth, media.videoHeight));
        commit();
        setCropMode(true);
      }, 'Format du recadrage', 'is-grid-3'),
      h('button', { class: 'btn is-primary is-wide', type: 'button', onClick: () => setTool('select') }, icon('crop'), 'Terminer le recadrage'),
      h(
        'div',
        { class: 'row is-wrap' },
        h('button', { class: 'btn', type: 'button', title: 'Pivoter à gauche', 'aria-label': 'Pivoter à gauche', onClick: () => rotateView(-1) }, icon('rotateLeft')),
        h('button', { class: 'btn', type: 'button', title: 'Pivoter à droite', 'aria-label': 'Pivoter à droite', onClick: () => rotateView(1) }, icon('rotateRight')),
        h('button', { class: `btn${edit.flipH ? ' is-on' : ''}`, type: 'button', title: 'Miroir horizontal', 'aria-label': 'Miroir horizontal', 'aria-pressed': String(edit.flipH), onClick: () => { edit.flipH = !edit.flipH; commit(); renderPanel(); } }, icon('flipH')),
        h('button', { class: `btn${edit.flipV ? ' is-on' : ''}`, type: 'button', title: 'Miroir vertical', 'aria-label': 'Miroir vertical', 'aria-pressed': String(edit.flipV), onClick: () => { edit.flipV = !edit.flipV; commit(); renderPanel(); } }, icon('flipV')),
      ),
      edit.crop
        ? h('button', { class: 'btn is-quiet', type: 'button', onClick: () => { edit.crop = null; commit(); setCropMode(true); } }, 'Retirer le recadrage')
        : null,
    );
  }

  function selectSection() {
    // The burn happens on save: saying it once something is drawn avoids the
    // note on an untouched clip.
    const drawn = isVideo && edit.objects.length > 0;
    return section(
      'Aucune sélection',
      h('p', { class: 'editor-hint' }, toolHint('select', mediaType())),
      drawn ? h('p', { class: 'meta' }, 'Les retouches sont gravées dans la vidéo au moment de l’enregistrement.') : null,
    );
  }

  function coverSection() {
    if (!isVideo || !onCover) {
      return null;
    }
    return section(
      'Miniature',
      h('p', { class: 'meta' }, 'L’image de la carte du board\u00A0: celle que le lecteur affiche à l’instant où tu cliques.'),
      h(
        'button',
        { class: 'btn is-wide', type: 'button', title: 'Prendre l’image du lecteur comme miniature', onClick: () => onCover(currentTime()) },
        icon('image'),
        'Définir comme miniature',
      ),
    );
  }

  function setOutput(next) {
    if (edit.output === next) {
      return;
    }
    edit.output = next;
    if (next === 'audio') {
      setCropMode(false, true);
    }
    commit();
    ensureTool();
    renderPanel();
  }

  function setSpeed(speed) {
    edit.speed = speed;
    commit();
    renderPanel();
  }

  // Any speed the server accepts, typed as "1,3" or "0.8".
  function speedField() {
    const custom = !SPEEDS.includes(edit.speed);
    const field = h('input', {
      class: `field speed-field${custom ? ' is-active' : ''}`,
      inputmode: 'decimal',
      'aria-label': `Vitesse personnalisée (de ${formatSpeed(MIN_SPEED)} à ${formatSpeed(MAX_SPEED)})`,
      title: `De ${formatSpeed(MIN_SPEED)} à ${formatSpeed(MAX_SPEED)}`,
      placeholder: '1,3',
      value: custom ? String(edit.speed).replace('.', ',') : '',
      onChange: () => {
        const speed = parseSpeed(field.value);
        if (speed === null) {
          field.value = custom ? String(edit.speed).replace('.', ',') : '';
          return;
        }
        setSpeed(speed);
      },
    });
    return h(
      'label',
      { class: 'editor-field' },
      h('span', null, 'Autre vitesse'),
      h('span', { class: 'editor-field-tail' }, field, h('span', { class: 'meta' }, '×')),
    );
  }

  // --- display scale (board item setting, no re-encode) ---
  function setPreviewShown(next) {
    if (!preview) {
      return;
    }
    previewShown = next;
    // The preview takes the stage over, like the picture editor does while its
    // display tool is open.
    if (stageZoom) {
      stageZoom.setVisible(!previewShown);
    } else {
      stageContent.hidden = previewShown;
    }
    if (previewShown) {
      preview.show();
      previewFrames.start();
    } else {
      previewFrames.stop();
      preview.hide();
    }
    if (syncPreviewToggle) {
      syncPreviewToggle();
    }
  }

  function setDisplayScale(next) {
    const value = normalizeDisplayScale(next);
    if (value === displayScale) {
      return;
    }
    displayScale = value;
    if (syncScaleFields) {
      syncScaleFields();
    }
    // The preview is the point of this setting: it follows every move.
    if (preview) {
      preview.invalidate();
    }
    afterChange();
  }

  // Size the media takes on the overlay: natural size × scale, capped by the
  // display zone minus its header.
  function displaySizeLine() {
    const size = resultPixelSize();
    if (!size || !preview) {
      return '';
    }
    const shown = displayedImageSize({
      width: size.width,
      height: size.height,
      scalePercent: displayScale,
      ...displayZoneLimits({ zoneWidth: preview.zone.width, zoneHeight: preview.zone.height }),
    });
    // Without a known zone the numbers come from the assumed 1080p screen, so
    // they are an estimate rather than a cap the overlay will apply.
    const note = preview.zone.known
      ? shown.capped
        ? ' (plafonné par la zone, en-tête compris)'
        : ''
      : ` (estimation sur une zone ${preview.zone.width}\u00A0×\u00A0${preview.zone.height}\u00A0px)`;
    return `À l’écran\u00A0: ${shown.width}\u00A0×\u00A0${shown.height}\u00A0px${note}`;
  }

  function sizePanel() {
    const picture = resultPixelSize() || { width: 0, height: 0 };
    const line = h('p', { class: 'meta' }, displaySizeLine());
    const value = h('span', { class: 'editor-value' }, `${displayScale}\u00A0%`);
    // Same span as the number field, so the presets never push the cursor out of range.
    const range = h('input', {
      type: 'range',
      min: String(MIN_DISPLAY_SCALE_PERCENT),
      max: String(MAX_DISPLAY_SCALE_PERCENT),
      step: '1',
      value: String(clamp(displayScale, MIN_DISPLAY_SCALE_PERCENT, MAX_DISPLAY_SCALE_PERCENT)),
      onInput: () => setDisplayScale(Number(range.value)),
    });
    resetOnDoubleClick(range, DEFAULT_DISPLAY_SCALE_PERCENT);
    const number = h('input', {
      class: 'field',
      type: 'number',
      min: String(MIN_DISPLAY_SCALE_PERCENT),
      max: String(MAX_DISPLAY_SCALE_PERCENT),
      step: '1',
      inputmode: 'numeric',
      value: String(displayScale),
      onInput: () => {
        const parsed = parseDisplayScale(number.value);
        if (parsed.ok) {
          setDisplayScale(parsed.value);
        }
      },
      onChange: () => {
        const parsed = parseDisplayScale(number.value);
        if (!parsed.ok) {
          number.value = String(displayScale);
        }
      },
    });
    // Both controls and the live size follow any change, whichever one moved.
    syncScaleFields = () => {
      value.textContent = `${displayScale}\u00A0%`;
      range.value = String(clamp(displayScale, MIN_DISPLAY_SCALE_PERCENT, MAX_DISPLAY_SCALE_PERCENT));
      number.value = String(displayScale);
      line.textContent = displaySizeLine();
    };
    const preset = (percent, label) =>
      h('button', { class: 'btn', type: 'button', onClick: () => setDisplayScale(percent) }, label);
    // Switching between the montage and the overlay preview swaps the stage, so
    // the button and its note are updated in place instead of rebuilding the
    // panel under the pointer.
    const toggle = h('button', { class: 'btn is-wide', type: 'button', onClick: () => setPreviewShown(!previewShown) });
    const note = h('p', { class: 'meta' });
    syncPreviewToggle = () => {
      toggle.textContent = previewShown ? 'Revenir au montage' : 'Aperçu sur l’overlay';
      toggle.classList.toggle('is-on', previewShown);
      toggle.setAttribute('aria-pressed', String(previewShown));
      note.hidden = !previewShown;
      note.textContent = `L’aperçu montre le média sur l’overlay, en-tête de ${OVERLAY_MEDIA_RESERVED_HEIGHT}\u00A0px compris. Une légende sous le média n’y est pas représentée.`;
    };
    syncPreviewToggle();
    return section(
      'Taille à l’affichage',
      h(
        'p',
        { class: 'meta' },
        `${isVideo ? 'Vidéo' : 'Pochette'}\u00A0: ${picture.width}\u00A0×\u00A0${picture.height}\u00A0px · `,
        preview && preview.zone.known
          ? `zone\u00A0: ${preview.zone.width}\u00A0×\u00A0${preview.zone.height}\u00A0px`
          : 'zone d’affichage inconnue',
      ),
      !isVideo && !(artwork && artwork.naturalWidth > 0)
        ? h('p', { class: 'meta' }, 'Ce son n’a pas de pochette\u00A0: l’échelle ne changera rien à l’écran.')
        : null,
      h('label', { class: 'editor-slider' }, h('span', { class: 'editor-slider-head' }, 'Échelle', value), range),
      h('label', { class: 'editor-field' }, h('span', null, 'Valeur\u00A0(%)'), number),
      h(
        'div',
        { class: 'editor-presets is-three' },
        preset(150, '150\u00A0%'),
        preset(200, '200\u00A0%'),
        preset(300, '300\u00A0%'),
      ),
      h(
        'div',
        { class: 'editor-presets is-two' },
        preset(MAX_DISPLAY_SCALE_PERCENT, 'Remplir la zone'),
        preset(DEFAULT_DISPLAY_SCALE_PERCENT, 'Taille d’origine'),
      ),
      line,
      toggle,
      note,
    );
  }

  // Where the playhead is, in seconds: the frame the player shows.
  const currentTime = () => Math.round(media.currentTime * 1000) / 1000;

  // The format of the result is not a tool: it stays in the top bar, where it
  // is reachable whatever the panel shows.
  const formatSelect = h(
    'select',
    { class: 'field', 'aria-label': 'Format du résultat', onChange: () => setOutput(formatSelect.value) },
    h('option', { value: 'same' }, 'Vidéo'),
    h('option', { value: 'audio' }, 'Son'),
    h('option', { value: 'gif' }, 'GIF'),
  );
  if (isVideo) {
    frame.setExtra(h('label', { class: 'editor-format' }, h('span', null, 'Enregistrer en'), formatSelect));
  }

  function renderPanel() {
    ensureTool();
    // Leaving the display tool leaves the overlay preview: the way back to the
    // montage lives in that panel alone.
    if (previewShown && tool !== 'display') {
      setPreviewShown(false);
    }
    if (annotations) {
      annotations.setEnabled(picture() && !cropMode);
      annotations.setInteractive(layerInteractive());
    }
    const hasSelection = Boolean(annotations && tool === 'select' && annotations.hasSelection());
    const sections = panelKeys(mediaType(), tool, { hasSelection }).map((key) => {
      switch (key) {
        case 'trim': return trimSection();
        case 'speed': return speedSection();
        case 'sound': return soundSection();
        case 'crop': return cropSection();
        case 'select': return selectSection();
        case 'selection': return annotations.selectionPanel(annotations.selected());
        case 'display': return sizePanel();
        case 'cover': return coverSection();
        default: return annotations ? annotations.panelFor(key) : null;
      }
    });
    frame.panel.replaceChildren(...sections.filter(Boolean), infoPanel());
    frame.panel.hidden = false;
    formatSelect.value = edit.output;
    renderRail();
    updateCutControls();
  }

  const resizeObserver = new ResizeObserver(() => {
    layoutVideo();
    paintTimeline(true);
  });
  resizeObserver.observe(frame.stage);
  resizeObserver.observe(track);

  renderPanel();
  afterChange();
  playback = createMontagePlayback({
    montage: montageTimeline.model,
    kind,
    player,
    mix: playbackMix,
    onUpdate: ({ playing }) => {
      montageTimeline.setPlayhead();
      setPlayIcon(playing);
    },
  });
  void playback.seek(0);
  requestAnimationFrame(tick);
  refreshMix();
  if (isVideo) {
    buildStrip().catch(() => {});
  }

  return {
    canUndo: () => historyIndex > 0,
    canRedo: () => historyIndex < history.length - 1,
    undo: () => {
      if (historyIndex > 0) {
        restore(historyIndex - 1);
      }
    },
    redo: () => {
      if (historyIndex < history.length - 1) {
        restore(historyIndex + 1);
      }
    },
    isDirty: () =>
      history[historyIndex] !== history[0] ||
      displayScale !== initialScale ||
      montageTimeline.isEdited(),
    pixelsDirty: () => history[historyIndex] !== history[0],
    scaleDirty: () => displayScale !== initialScale,
    displayScalePercent: () => displayScaleForStorage(displayScale),
    recipe: currentRecipe,
    problem: () =>
      pendingImportsText() ||
      (montageTimeline.model.clips.length === 0 ? 'La timeline est vide.' : avEditProblem(edit, duration)),
    output: () => edit.output,
    montageEdited: () => montageTimeline.isEdited(),
    montagePayload: (options) => montageTimeline.composePayload(options),
    // Called once the compose request is accepted: the queued job then owns
    // the temporary uploads, so closing the editor must not delete them.
    keepSources: (itemIds) => montageTimeline.keepSources(itemIds),
    onKey(event, typing) {
      if (typing) {
        return false;
      }
      // The drawing tools own Delete, Escape, Enter and the arrows while an
      // element is selected and the layer takes the pointer; without one they
      // fall through to the timeline.
      if (annotations && layerInteractive() && annotations.handleKey(event)) {
        return true;
      }
      if (event.key === ' ') {
        // A focused button keeps its own Space.
        if (event.target instanceof HTMLButtonElement) {
          return false;
        }
        togglePlay();
        return true;
      }
      const key = event.key.toLowerCase();
      if (key === 'i') {
        markSelection('start');
        return true;
      }
      if (key === 'o') {
        markSelection('end');
        return true;
      }
      if (event.key === 'Delete' || event.key === 'Backspace') {
        // A range picked with the cut tool goes first; otherwise the key
        // removes the selected clip of the timeline.
        if (selection) {
          cutSelection();
        } else {
          montageTimeline.deleteSelected();
        }
        return true;
      }
      if (key === 's' && !event.ctrlKey && !event.metaKey && !event.altKey) {
        montageTimeline.splitAtPlayhead();
        return true;
      }
      if (event.key === 'Enter' && selection && !(event.target instanceof HTMLButtonElement)) {
        keepSelection();
        return true;
      }
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
        const step = (event.shiftKey ? 1 : 0.1) * (event.key === 'ArrowLeft' ? -1 : 1);
        void playback.seek(playback.time() + step);
        return true;
      }
      if (event.key === 'Escape') {
        // Escape leaves the crop tool the same way its button does.
        if (tool === 'crop') {
          setTool('select');
          return true;
        }
        if (selection) {
          setSelection(null);
          return true;
        }
      }
      return false;
    },
    destroy() {
      destroyed = true;
      playback.pause();
      if (montageMix) {
        montageMix.destroy();
      }
      montageTimeline.destroy();
      resizeObserver.disconnect();
      timelinePan.destroy();
      if (stageZoom) {
        stageZoom.destroy();
      }
      if (annotations) {
        annotations.destroy();
      }
      if (preview) {
        previewFrames.stop();
        preview.destroy();
      }
      media.pause();
      media.removeAttribute('src');
      media.load();
      if (graph) {
        graph.context.close().catch(() => {});
      }
    },
  };
}
