// The loading spinner over the media on screen. It protects what the viewer
// sees while a media waits for data:
// - it appears only after its delay, so a wait served at once never flashes;
// - never before the media showed anything (the first load keeps its look);
// - on a seek (paused or not), a stall, and a live reconnecting, then leaves
//   as soon as the media plays again;
// - the live reconnection itself still reloads the relay and plays;
// - every media that shows a picture has it, the videos of a tweet card too;
//   a sound without picture has nothing to put it on and shows none.

import assert from 'node:assert/strict';
import test from 'node:test';

import { LOADING_DELAY_MS, attachLoadingIndicator, isWaitingForData } from '../../web/app/core/media-loading.js';
import { createOverlayLegacyTweetCardRendererUtils } from '../../web/dist/renderer/overlay/legacy-tweet-card-renderer.js';
import {
  LIVE_RECONNECT_DELAY_MS,
  createOverlayLegacyMediaRenderUtils,
} from '../../web/dist/renderer/overlay/legacy-media-render-utils.js';

class FakeNode {
  constructor(tagName = 'div') {
    this.tagName = tagName;
    this.children = [];
    this.parent = null;
    this.attributes = {};
    this.classes = new Set();
    this.listeners = {};
    this.style = {};
    this.dataset = {};
    this.className = '';
    const node = this;
    this.classList = {
      add: (name) => node.classes.add(name),
      remove: (name) => node.classes.delete(name),
      contains: (name) => node.classes.has(name),
    };
  }

  appendChild(child) {
    this.children.push(child);
    child.parent = this;
    return child;
  }

  remove() {
    if (this.parent) {
      this.parent.children = this.parent.children.filter((child) => child !== this);
      this.parent = null;
    }
  }

  setAttribute(name, value) {
    this.attributes[name] = value;
  }

  // A text node has no links.
  querySelectorAll() {
    return [];
  }

  addEventListener(name, handler) {
    (this.listeners[name] ||= []).push(handler);
  }

  removeEventListener(name, handler) {
    this.listeners[name] = (this.listeners[name] || []).filter((entry) => entry !== handler);
  }

  dispatch(name) {
    for (const handler of [...(this.listeners[name] || [])]) {
      handler({ type: name, target: this });
    }
  }
}
globalThis.HTMLElement = FakeNode;

class FakeMedia extends FakeNode {
  constructor() {
    super('video');
    this.readyState = 0;
    this.paused = false;
    this.ended = false;
    this.seeking = false;
    this.error = null;
    this.srcHistory = [];
    this.loadCalls = 0;
    this.playCalls = 0;
  }

  set src(value) {
    this.srcHistory.push(value);
  }

  get src() {
    return this.srcHistory[this.srcHistory.length - 1];
  }

  load() {
    this.loadCalls += 1;
  }

  play() {
    this.playCalls += 1;
    return Promise.resolve();
  }

  // The media showed its first picture and plays.
  start() {
    this.readyState = 4;
    this.dispatch('loadeddata');
    this.dispatch('playing');
  }
}

function fakeTimers() {
  const timers = [];
  return {
    timers,
    setTimeout(callback, delayMs) {
      const timer = { id: timers.length + 1, callback, delayMs, cleared: false, ran: false };
      timers.push(timer);
      return timer.id;
    },
    clearTimeout(id) {
      const timer = timers.find((entry) => entry.id === id);
      if (timer) {
        timer.cleared = true;
      }
    },
    run(delayMs) {
      for (const timer of timers.filter((entry) => !entry.cleared && !entry.ran && entry.delayMs === delayMs)) {
        timer.ran = true;
        timer.callback();
      }
    },
    pending(delayMs) {
      return timers.filter((entry) => !entry.cleared && !entry.ran && entry.delayMs === delayMs).length;
    },
  };
}

const fakeDocument = { createElement: (tagName) => new FakeNode(tagName) };

function attach() {
  const element = new FakeMedia();
  const container = new FakeNode();
  container.appendChild(element);
  const clock = fakeTimers();
  const loading = attachLoadingIndicator({
    element,
    container,
    document: fakeDocument,
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
  });
  const visible = () => loading.node.classes.has('is-visible');
  return { element, container, clock, loading, visible };
}

test('the spinner comes after the media and starts hidden', () => {
  const { container, element, loading, visible } = attach();

  assert.equal(container.children[0], element, 'the header layout measures the media as the first child');
  assert.equal(container.children[1], loading.node);
  assert.equal(loading.node.tagName, 'div');
  assert.equal(loading.node.className, 'overlay-media-loading');
  assert.equal(loading.node.attributes['aria-hidden'], 'true');
  assert.equal(visible(), false);
});

test('a seek to a position not received shows the spinner after its delay', () => {
  const { element, clock, visible } = attach();
  element.start();

  element.seeking = true;
  element.readyState = 1;
  element.dispatch('seeking');
  assert.equal(visible(), false, 'nothing before the delay');
  assert.equal(LOADING_DELAY_MS, 300);
  assert.equal(clock.pending(LOADING_DELAY_MS), 1);

  clock.run(LOADING_DELAY_MS);
  assert.equal(visible(), true);

  element.seeking = false;
  element.readyState = 4;
  element.dispatch('seeked');
  element.dispatch('playing');
  assert.equal(visible(), false);
});

test('a seek served before the delay never shows the spinner', () => {
  const { element, clock, visible } = attach();
  element.start();

  element.seeking = true;
  element.dispatch('seeking');
  element.seeking = false;
  element.dispatch('seeked');
  clock.run(LOADING_DELAY_MS);

  assert.equal(visible(), false);
  assert.ok(clock.timers.every((timer) => timer.cleared || timer.ran));
});

test('the first load shows no spinner', () => {
  const { element, clock, visible } = attach();

  element.dispatch('waiting');
  element.seeking = true;
  element.dispatch('seeking');
  clock.run(LOADING_DELAY_MS);

  assert.equal(visible(), false);
});

test('a media that loaded but does not play yet shows no spinner', () => {
  const { element, clock, visible } = attach();

  element.readyState = 2;
  element.paused = true;
  element.dispatch('loadeddata');
  clock.run(LOADING_DELAY_MS);

  assert.equal(visible(), false);
});

test('a second wait before the delay does not outlive the resume', () => {
  const { element, clock, visible } = attach();
  element.start();

  element.readyState = 2;
  element.dispatch('waiting');
  element.dispatch('waiting');
  element.readyState = 4;
  element.dispatch('playing');
  clock.run(LOADING_DELAY_MS);

  assert.equal(visible(), false);
});

test('a seek while paused shows the spinner until the position is there', () => {
  const { element, clock, visible } = attach();
  element.start();
  element.paused = true;
  element.dispatch('pause');
  assert.equal(visible(), false, 'a pause alone waits for nothing');

  element.seeking = true;
  element.readyState = 1;
  element.dispatch('seeking');
  clock.run(LOADING_DELAY_MS);
  assert.equal(visible(), true);

  element.seeking = false;
  element.readyState = 2;
  element.dispatch('seeked');
  assert.equal(visible(), false, 'a paused media needs only its picture');
});

test('a stall shows the spinner, the resume hides it', () => {
  const { element, clock, visible } = attach();
  element.start();

  element.readyState = 2;
  element.dispatch('waiting');
  clock.run(LOADING_DELAY_MS);
  assert.equal(visible(), true);

  element.readyState = 3;
  element.dispatch('canplay');
  assert.equal(visible(), false);
});

test('a media that reached its end or failed shows no spinner', () => {
  const ended = attach();
  ended.element.start();
  ended.element.ended = true;
  ended.element.readyState = 2;
  ended.element.dispatch('ended');
  ended.clock.run(LOADING_DELAY_MS);
  assert.equal(ended.visible(), false);

  const failed = attach();
  failed.element.start();
  failed.element.readyState = 1;
  failed.element.error = { code: 3 };
  failed.element.dispatch('error');
  failed.clock.run(LOADING_DELAY_MS);
  assert.equal(failed.visible(), false);
});

test('a hold shows the spinner until the media plays again', () => {
  const { element, clock, loading, visible } = attach();
  element.start();
  element.ended = true;
  element.dispatch('ended');

  loading.hold();
  clock.run(LOADING_DELAY_MS);
  assert.equal(visible(), true);

  // Reloading the source empties the element: the hold goes on.
  element.readyState = 0;
  element.dispatch('emptied');
  assert.equal(visible(), true);

  element.ended = false;
  element.readyState = 4;
  element.dispatch('playing');
  assert.equal(visible(), false);
});

test('a pause, an end or a failure hides the spinner of a stall', () => {
  for (const [event, change] of [
    ['pause', (element) => { element.paused = true; }],
    ['ended', (element) => { element.ended = true; }],
    ['error', (element) => { element.error = { code: 2 }; }],
  ]) {
    const { element, clock, visible } = attach();
    element.start();
    element.readyState = 2;
    element.dispatch('waiting');
    clock.run(LOADING_DELAY_MS);
    assert.equal(visible(), true);

    change(element);
    element.dispatch(event);

    assert.equal(visible(), false, event);
  }
});

test('a new source after the first picture shows the spinner', () => {
  const { element, clock, visible } = attach();
  element.start();

  element.readyState = 0;
  element.dispatch('emptied');
  clock.run(LOADING_DELAY_MS);

  assert.equal(visible(), true);
});

test('waiting for data needs a media that showed something', () => {
  const media = { seeking: true, paused: false, ended: false, readyState: 0 };
  assert.equal(isWaitingForData(media, { hadData: false, held: true }), false);
  assert.equal(isWaitingForData(media, { hadData: true, held: false }), true);
  assert.equal(isWaitingForData({ ...media, seeking: false, readyState: 3 }, { hadData: true, held: false }), false);
  assert.equal(isWaitingForData({ ...media, seeking: false, readyState: 2 }, { hadData: true, held: false }), true);
  assert.equal(isWaitingForData({ ...media, error: {} }, { hadData: true, held: true }), true);
});

// The real render path of a live, with the spinner of the page. Without
// `timers`, the page's own timers.
async function renderLive({ timers = true } = {}) {
  const element = new FakeMedia();
  const container = new FakeNode();
  const clock = fakeTimers();
  const state = {};
  await createOverlayLegacyMediaRenderUtils().renderMedia({
    payload: { jobId: 'job-1', media: { kind: 'live', url: 'https://api.test/overlay/live/job-1?sig=a' } },
    state,
    document: fakeDocument,
    buildAuthorizedMediaUrl: (url) => url,
    setActiveObjectUrl: () => {},
    createMediaElement: () => element,
    attachMediaDiagnostics: () => {},
    ensureMediaFrame: () => container,
    mediaLayer: container,
    attachMediaElement: ({ targetContainer, element: media }) => {
      targetContainer.appendChild(media);
      return true;
    },
    scheduleMediaHeaderLayout: () => {},
    applyVolume: () => {},
    setActivePlayableElement: (next) => {
      state.activePlayableElement = next;
    },
    applyMediaStartOffset: () => {},
    resolveStartOffsetSec: () => null,
    resumeCountdown: () => {},
    pauseCountdown: () => {},
    setPlaybackState: () => {},
    clearOverlay: () => {},
    logAutoplayError: () => {},
    ...(timers ? { setTimeout: clock.setTimeout, clearTimeout: clock.clearTimeout } : {}),
  });
  const spinner = container.children.find((child) => child.className === 'overlay-media-loading');
  return { element, container, clock, state, spinner };
}

test('a live that stalls shows the spinner, its resume hides it', async () => {
  const live = await renderLive();
  assert.ok(live.spinner, 'every played media gets the spinner');
  assert.equal(live.container.children[0], live.element);
  live.element.start();

  live.element.readyState = 2;
  live.element.dispatch('waiting');
  live.clock.run(LOADING_DELAY_MS);
  assert.equal(live.spinner.classes.has('is-visible'), true);

  live.element.readyState = 4;
  live.element.dispatch('playing');
  assert.equal(live.spinner.classes.has('is-visible'), false);
});

test('a live reconnecting keeps the spinner until it plays, and reconnects as before', async () => {
  const live = await renderLive();
  live.element.start();
  const playsBefore = live.element.playCalls;

  live.element.ended = true;
  live.element.dispatch('ended');
  live.clock.run(LOADING_DELAY_MS);
  assert.equal(live.spinner.classes.has('is-visible'), true, 'the delay before reconnecting shows it');

  live.clock.run(LIVE_RECONNECT_DELAY_MS);
  assert.deepEqual(live.element.srcHistory, [
    'https://api.test/overlay/live/job-1?sig=a',
    'https://api.test/overlay/live/job-1?sig=a',
  ]);
  assert.equal(live.element.loadCalls, 1);
  assert.equal(live.element.playCalls, playsBefore + 1);
  live.element.readyState = 0;
  live.element.dispatch('emptied');
  assert.equal(live.spinner.classes.has('is-visible'), true, 'still waiting for the relay');

  live.element.ended = false;
  live.element.readyState = 4;
  live.element.dispatch('playing');
  assert.equal(live.spinner.classes.has('is-visible'), false);
});

test('a live that fails shows the spinner while it reconnects', async () => {
  const live = await renderLive();
  live.element.start();

  live.element.error = { code: 2 };
  live.element.dispatch('error');
  live.clock.run(LOADING_DELAY_MS);
  assert.equal(live.spinner.classes.has('is-visible'), true);

  live.clock.run(LIVE_RECONNECT_DELAY_MS);
  assert.equal(live.element.loadCalls, 1);
  live.element.error = null;
  live.element.readyState = 4;
  live.element.dispatch('playing');
  assert.equal(live.spinner.classes.has('is-visible'), false);
});

test('a live that resumes before the delay never shows the spinner', async () => {
  const live = await renderLive();
  live.element.start();

  live.element.readyState = 2;
  live.element.dispatch('waiting');
  live.element.readyState = 4;
  live.element.dispatch('playing');
  live.clock.run(LOADING_DELAY_MS);

  assert.equal(live.spinner.classes.has('is-visible'), false);
});

test('the spinner runs on the timers of the page by default', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const live = await renderLive({ timers: false });
  live.element.start();

  live.element.readyState = 2;
  live.element.dispatch('waiting');
  t.mock.timers.tick(LOADING_DELAY_MS);
  assert.equal(live.spinner.classes.has('is-visible'), true);

  live.element.readyState = 4;
  live.element.dispatch('playing');
  assert.equal(live.spinner.classes.has('is-visible'), false);
});

// The page document: its videos are fake media. As the DOM, it makes no
// element of an invalid name.
const pageDocument = {
  createElement(tagName) {
    if (!/^[a-z][a-z0-9-]*$/i.test(tagName)) {
      throw new Error(`InvalidCharacterError: "${tagName}"`);
    }
    return tagName === 'video' ? new FakeMedia() : new FakeNode(tagName);
  },
};

// The real render path of a sound, with its picture or without.
async function renderSound({ artworkUrl = null, attached = true } = {}) {
  const element = new FakeMedia();
  element.tagName = 'audio';
  const container = new FakeNode();
  const clock = fakeTimers();
  const state = {};
  // The picture of a sound is made by the page's own document.
  const previous = globalThis.document;
  globalThis.document = pageDocument;
  try {
    await createOverlayLegacyMediaRenderUtils().renderMedia({
      payload: {
        jobId: 'job-1',
        media: { kind: 'audio', url: 'https://api.test/overlay/media/a1?sig=a', ...(artworkUrl ? { artworkUrl } : {}) },
      },
      state,
      document: fakeDocument,
      buildAuthorizedMediaUrl: (url) => url,
      setActiveObjectUrl: () => {},
      createMediaElement: () => element,
      attachMediaDiagnostics: () => {},
      ensureMediaFrame: () => container,
      mediaLayer: container,
      attachMediaElement: ({ targetContainer, element: media }) => {
        targetContainer.appendChild(media);
        return attached;
      },
      scheduleMediaHeaderLayout: () => {},
      applyVolume: () => {},
      setActivePlayableElement: (next) => {
        state.activePlayableElement = next;
      },
      applyMediaStartOffset: () => {},
      resolveStartOffsetSec: () => null,
      resumeCountdown: () => {},
      pauseCountdown: () => {},
      setPlaybackState: () => {},
      clearOverlay: () => {},
      logAutoplayError: () => {},
      setTimeout: clock.setTimeout,
      clearTimeout: clock.clearTimeout,
    });
  } finally {
    globalThis.document = previous;
  }
  const spinner = () => container.children.find((child) => child.className === 'overlay-media-loading');
  const artwork = container.children.find((child) => child.className === 'overlay-media-artwork');
  return { element, container, clock, spinner, artwork };
}

test('a sound with its picture shows the spinner over the picture', async () => {
  const sound = await renderSound({ artworkUrl: 'https://api.test/overlay/media/a1/artwork' });
  assert.equal(sound.container.children[0], sound.artwork, 'the picture is what the sound shows');
  assert.ok(sound.spinner());
  sound.element.start();

  sound.element.seeking = true;
  sound.element.dispatch('seeking');
  sound.clock.run(LOADING_DELAY_MS);

  assert.equal(sound.spinner().classes.has('is-visible'), true);
});

test('a sound without picture shows no spinner: nothing of it is on screen', async () => {
  const sound = await renderSound();

  assert.equal(sound.spinner(), undefined);
  assert.equal(sound.clock.timers.length, 0);
});

test('a sound whose picture fails takes the spinner away with it', async () => {
  const sound = await renderSound({ artworkUrl: 'https://api.test/overlay/media/a1/artwork' });

  sound.artwork.dispatch('error');

  assert.equal(sound.spinner(), undefined);
  assert.ok(!sound.container.children.includes(sound.artwork));
});

test('a picture that fails after its sound could not be attached throws nothing', async () => {
  const sound = await renderSound({ artworkUrl: 'https://api.test/overlay/media/a1/artwork', attached: false });
  assert.equal(sound.spinner(), undefined);

  sound.artwork.dispatch('error');

  assert.ok(!sound.container.children.includes(sound.artwork));
});

test('a video of a tweet card shows the spinner over its own picture', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const previous = { document: globalThis.document, DOMParser: globalThis.DOMParser };
  globalThis.document = pageDocument;
  globalThis.DOMParser = class {
    parseFromString() {
      return { body: { textContent: 'A tweet' } };
    }
  };
  let card;
  try {
    card = createOverlayLegacyTweetCardRendererUtils({ getInlineVideoRoleLabel: () => '' }).createTweetCardDom({
      model: { html: '<p>A tweet</p>', videos: [{ url: 'https://video.test/1.mp4' }, { url: 'https://video.test/2.mp4' }] },
    });
  } finally {
    Object.assign(globalThis, previous);
  }
  const [first, second] = card.inlineVideoElements;
  const spinnerOf = (video) => video.parent.children.find((child) => child.className === 'overlay-media-loading');
  assert.ok(spinnerOf(first) && spinnerOf(second), 'each video has its own');
  assert.equal(first.parent.className, 'overlay-tweet-inline-frame', 'over the video, not its label');
  assert.equal(first.parent.children[0], first);
  first.start();

  first.readyState = 2;
  first.dispatch('waiting');
  t.mock.timers.tick(LOADING_DELAY_MS);

  assert.equal(spinnerOf(first).classes.has('is-visible'), true);
  assert.equal(spinnerOf(second).classes.has('is-visible'), false);
  first.readyState = 4;
  first.dispatch('playing');
  assert.equal(spinnerOf(first).classes.has('is-visible'), false);

  // A wait that ends before the delay shows nothing.
  first.readyState = 2;
  first.dispatch('waiting');
  first.readyState = 4;
  first.dispatch('playing');
  t.mock.timers.tick(LOADING_DELAY_MS);
  assert.equal(spinnerOf(first).classes.has('is-visible'), false);
});
