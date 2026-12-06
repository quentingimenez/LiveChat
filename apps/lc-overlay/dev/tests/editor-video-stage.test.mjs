// Éditeur vidéo — la vidéo sur la scène, ajustée puis zoomée.
//
// Ce que ce fichier protège :
//  - à l'ouverture, la vidéo est ajustée à la place utile de la scène (son
//    cadre moins les marges) : elle y tient, la touche sur un côté, garde son
//    format et se montre entière, en paysage comme en portrait ;
//  - zoomée (Ctrl + molette sur la scène), l'élément vidéo garde la taille de
//    la fenêtre de la scène : il ne grandit jamais au-delà du cadre, seul son
//    object-view-box choisit la partie montrée. Une vidéo qui bouge ou grandit
//    à l'écran perd le plan matériel de Chromium et paraît pâle sur un écran à
//    large gamut (voir stage-zoom-layout.test.mjs pour les calculs du zoom) ;
//  - le calque de dessin suit l'échelle du zoom : il couvre toujours la même
//    image source que le calque du cadre.
//
// av.js tourne pour de vrai sur le faux DOM de helpers/fake-editor-dom.mjs,
// avec une vraie timeline de montage ; le test lit les styles posés sur la
// scène, sans recopier le calcul.

import assert from 'node:assert/strict';
import { after, test } from 'node:test';

import { addClip, addSource, createMontage } from '../../web/app/views/editor/montage-model.js';
import { state } from '../../web/app/core/state.js';
import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
const { createMontageTimeline } = await import('../../web/app/views/editor/montage-timeline.js');
const { createAvEditor } = await import('../../web/app/views/editor/av.js');
const { STAGE_BAR, STAGE_PADDING } = await import('../../web/app/views/editor/stage-zoom.js');

after(() => dom.restore());

const VIDEO_URL = 'https://overlay.test/clip.mp4';

async function flush() {
  for (let round = 0; round < 20; round += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

// The real editor on a video of `width` × `height`, its montage holding that
// one clip.
async function videoEditor({ width = 640, height = 360 } = {}) {
  dom.reset();
  state.activeGuildId = 'guild-1';
  const montage = createMontage();
  const source = addSource(montage, { itemId: 'video-1', title: 'Vidéo', kind: 'video', durationSec: 6, mediaUrl: VIDEO_URL });
  assert.ok(source, 'the video source is added');
  assert.ok(addClip(montage, { sourceId: source.id, track: 'video' }), 'the video clip is added');
  dom.setMediaMetadata(VIDEO_URL, { durationSec: 6, videoWidth: width, videoHeight: height });
  const frame = dom.createFrame();
  let timeline = null;
  const editor = await createAvEditor({
    src: VIDEO_URL,
    blob: null,
    kind: 'video',
    durationHint: 6,
    title: 'Vidéo',
    frame,
    onChange: () => {},
    createTimeline: (options) => {
      const { initialSource, initialFiles, ...rest } = options;
      timeline = createMontageTimeline({ ...rest, montage, initialSource: null });
      return timeline;
    },
  });
  await flush();
  const viewport = frame.stage.querySelector('.stage-zoom');
  const videoFrame = frame.stage.querySelector('.av-frame');
  const media = frame.stage.querySelector('video');
  const frameLayer = frame.stage.querySelector('.av-frame-layer');
  const drawing = frame.stage.querySelector('.annot-box');
  assert.ok(viewport && videoFrame && media && frameLayer && drawing, 'the video sits in the zoomable stage');
  // The frame of the stage, without its scrollbar gutters, and what is left
  // for the fitted picture once the margins are taken.
  const room = { width: viewport.clientWidth - STAGE_BAR, height: viewport.clientHeight - STAGE_BAR };
  const usable = { width: room.width - STAGE_PADDING * 2, height: room.height - STAGE_PADDING * 2 };
  return { editor, timeline, viewport, videoFrame, media, frameLayer, drawing, room, usable };
}

const sizeOf = (node) => ({ width: parseFloat(node.style.width), height: parseFloat(node.style.height) });
// Within half a pixel: the sizes come out of different products.
const assertSameSize = (actual, expected, message) => {
  assert.ok(
    Math.abs(actual.width - expected.width) < 0.5 && Math.abs(actual.height - expected.height) < 0.5,
    `${message}: ${JSON.stringify(actual)} vs ${JSON.stringify(expected)}`,
  );
};
const insetOf = (media) => {
  const match = /^inset\((.*)\)$/.exec(media.style.objectViewBox || '');
  assert.ok(match, `object-view-box is an inset: ${media.style.objectViewBox}`);
  return match[1].split(/\s+/).map((side) => parseFloat(side));
};

function zoomIn(viewport, notches) {
  for (let notch = 0; notch < notches; notch += 1) {
    const wheel = { type: 'wheel', ctrlKey: true, deltaY: -120, deltaMode: 0, clientX: 400, clientY: 240 };
    viewport.dispatchEvent(wheel);
    assert.equal(wheel.defaultPrevented, true, 'the page zoom must not take over');
  }
}

for (const [label, width, height] of [['paysage', 640, 360], ['portrait', 360, 640]]) {
  test(`à l’ouverture, une vidéo en ${label} tient dans la place utile et se montre entière`, async () => {
    const { editor, timeline, videoFrame, media, usable } = await videoEditor({ width, height });
    const fitted = sizeOf(videoFrame);
    assert.ok(fitted.width > 0 && fitted.width <= usable.width + 0.5, `width ${fitted.width} in ${usable.width}`);
    assert.ok(fitted.height > 0 && fitted.height <= usable.height + 0.5, `height ${fitted.height} in ${usable.height}`);
    // As large as it can be: it touches the usable room on one side.
    assert.ok(
      Math.abs(fitted.width - usable.width) < 0.5 || Math.abs(fitted.height - usable.height) < 0.5,
      `the picture fills one side: ${JSON.stringify(fitted)} in ${JSON.stringify(usable)}`,
    );
    assert.ok(Math.abs(fitted.width / fitted.height - width / height) < 0.01, 'the picture keeps its format');
    assertSameSize(sizeOf(media), fitted, 'the video element fills its frame');
    assert.deepEqual(insetOf(media), [0, 0, 0, 0], 'nothing of the picture is cut');
    editor.destroy();
    timeline.destroy();
  });
}

test('zoomée, la vidéo garde la taille de la fenêtre et n’en montre qu’une partie', async () => {
  const { editor, timeline, viewport, videoFrame, media, room } = await videoEditor();
  const fitted = sizeOf(videoFrame);
  zoomIn(viewport, 10);
  const zoomed = sizeOf(videoFrame);
  assert.ok(zoomed.width <= room.width, `the video element stays in the frame (${zoomed.width} > ${room.width})`);
  assert.ok(zoomed.height <= room.height, `the video element stays in the frame (${zoomed.height} > ${room.height})`);
  assert.ok(zoomed.width >= fitted.width, 'zooming in never shrinks the window');
  assertSameSize(sizeOf(media), zoomed, 'the video element fills the window');
  const inset = insetOf(media);
  assert.ok(inset.every((side) => side >= 0), `no negative inset: ${inset}`);
  assert.ok(inset.some((side) => side > 0), 'only a part of the picture is shown');
  editor.destroy();
  timeline.destroy();
});

test('le calque de dessin suit l’échelle du zoom', async () => {
  const { editor, timeline, viewport, frameLayer, drawing } = await videoEditor();
  assertSameSize(sizeOf(drawing), sizeOf(frameLayer), 'the drawing covers the source frame');
  const before = sizeOf(frameLayer);
  zoomIn(viewport, 4);
  assert.ok(sizeOf(frameLayer).width > before.width, 'the source frame is larger once zoomed');
  assertSameSize(sizeOf(drawing), sizeOf(frameLayer), 'the drawing follows the new scale');
  editor.destroy();
  timeline.destroy();
});
