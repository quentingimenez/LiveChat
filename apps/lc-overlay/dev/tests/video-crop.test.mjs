// Black borders of a video, hidden by the overlay at display: the server sends
// them as ten-thousandths of each side (`media.crop`) and the file keeps them.
// What this protects: a cropped video shows only its picture (CSS
// `object-view-box`), takes the size of that picture when it has a display
// scale, and nothing else (an image, a video without crop, a malformed crop)
// is ever cut.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  createOverlayLegacyMediaRenderUtils,
  cropViewBox,
  croppedSize,
} from '../../web/dist/renderer/overlay/legacy-media-render-utils.js';

class FakeStyle {
  constructor() {
    this.values = new Map();
  }
  setProperty(name, value) {
    this.values.set(name, String(value));
  }
  getPropertyValue(name) {
    return this.values.get(name) ?? '';
  }
}
class FakeElement {
  constructor() {
    this.style = new FakeStyle();
    this.isConnected = true;
    this.listeners = {};
  }
  addEventListener(name, handler) {
    (this.listeners[name] ||= []).push(handler);
  }
  removeEventListener() {}
}
class FakeVideo extends FakeElement {
  constructor(width, height) {
    super();
    this.videoWidth = width;
    this.videoHeight = height;
  }
}
class FakeImage extends FakeElement {
  constructor(width, height) {
    super();
    this.naturalWidth = width;
    this.naturalHeight = height;
  }
}
class FakeLayer extends FakeElement {
  constructor(width, height) {
    super();
    this.clientWidth = width;
    this.clientHeight = height;
  }
}
globalThis.HTMLElement = FakeElement;
globalThis.HTMLImageElement = FakeImage;
globalThis.HTMLVideoElement = FakeVideo;
globalThis.window = {
  requestAnimationFrame(callback) {
    callback();
    return 0;
  },
  getComputedStyle() {
    return { marginBottom: '0px' };
  },
};

const LETTERBOX = { top: 3406, right: 0, bottom: 3406, left: 0 };

const { renderMedia } = createOverlayLegacyMediaRenderUtils();

async function render(media, element) {
  await renderMedia({
    payload: { jobId: 'job-1', media: { url: 'https://media.test/clip', ...media } },
    buildAuthorizedMediaUrl: (url) => url,
    setActiveObjectUrl: () => {},
    createMediaElement: () => element,
    attachMediaDiagnostics: () => {},
    ensureMediaFrame: () => new FakeElement(),
    mediaLayer: new FakeLayer(2000, 2000),
    attachMediaElement: () => true,
    scheduleMediaHeaderLayout: () => {},
    applyVolume: () => {},
    setActivePlayableElement: () => {},
    applyMediaStartOffset: () => {},
    resolveStartOffsetSec: () => null,
    resumeCountdown: () => {},
    pauseCountdown: () => {},
    setPlaybackState: () => {},
    clearOverlay: () => {},
    logAutoplayError: () => {},
  });
  return element;
}

test('a crop becomes the view box of the picture, side by side', () => {
  assert.equal(cropViewBox(LETTERBOX), 'inset(34.06% 0% 34.06% 0%)');
  assert.equal(
    cropViewBox({ top: 10, right: 3416, bottom: 20, left: 3415 }),
    'inset(0.1% 34.16% 0.2% 34.15%)',
  );
});

test('no crop, an empty crop or a malformed one hides nothing', () => {
  for (const crop of [
    undefined,
    null,
    {},
    { top: 0, right: 0, bottom: 0, left: 0 },
    { top: 3406, bottom: 3406 },
    { top: -1, right: 0, bottom: 0, left: 0 },
    { top: 'x', right: 0, bottom: 0, left: 0 },
    { top: 1.5, right: 0, bottom: 0, left: 0 },
    // Nothing would be left of the height.
    { top: 5000, right: 0, bottom: 5000, left: 0 },
  ]) {
    assert.equal(cropViewBox(crop), null, JSON.stringify(crop));
  }
});

test('the picture left by a crop keeps its own proportions', () => {
  // 1280 × (1 - 0.6812) = 408.06 rows.
  assert.deepEqual(croppedSize(720, 1280, LETTERBOX), { width: 720, height: 408.064 });
  assert.deepEqual(croppedSize(720, 1280, null), { width: 720, height: 1280 });
  assert.deepEqual(croppedSize(720, 1280, { top: 5000, right: 0, bottom: 5000, left: 0 }), {
    width: 720,
    height: 1280,
  });
});

test('a cropped video shows only its picture', async () => {
  const video = await render({ kind: 'video', crop: LETTERBOX }, new FakeVideo(720, 1280));
  assert.equal(video.style.objectViewBox, 'inset(34.06% 0% 34.06% 0%)');
});

test('a video without crop, and an image, are shown whole', async () => {
  const plain = await render({ kind: 'video' }, new FakeVideo(720, 1280));
  assert.equal(plain.style.objectViewBox, undefined);
  // Only a video is cropped, even if a crop came with an image.
  const image = await render({ kind: 'image', crop: LETTERBOX }, new FakeImage(720, 1280));
  assert.equal(image.style.objectViewBox, undefined);
});

test('a scaled cropped video takes the size of its picture, not of its frame', async () => {
  const video = await render(
    { kind: 'video', crop: LETTERBOX, displayScalePercent: 100 },
    new FakeVideo(720, 1280),
  );
  assert.equal(video.style.width, '720px');
  assert.equal(video.style.height, '408px');
});
