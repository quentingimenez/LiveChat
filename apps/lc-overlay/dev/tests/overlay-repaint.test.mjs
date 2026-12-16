// Once the shell has destroyed a board left closed, the GPU process of WebView2
// still holds the memory the board's page freed: it gives it back only when it
// draws, and an idle overlay draws nothing. The shell then sends
// `overlay://repaint`, and the overlay draws a few frames of one pixel that no
// one can see. This file protects that answer: frames that really change, a
// pixel that stays invisible and leaves no trace, one repaint at a time, and
// a bridge that listens to the very event the shell emits.
// The real `web/overlay.js` and `web/bridge.js` run here, with the rendering
// modules and Tauri replaced.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const source = readFileSync(new URL('../../web/overlay.js', import.meta.url), 'utf8');
const bridgeSource = readFileSync(new URL('../../web/bridge.js', import.meta.url), 'utf8');
const eventsSource = readFileSync(new URL('../../src/events.rs', import.meta.url), 'utf8');

function fakeDocument({ withBody = true } = {}) {
  const children = [];
  const body = {
    children,
    appendChild(node) {
      children.push(node);
      node.parent = body;
      return node;
    },
  };
  return {
    body: withBody ? body : null,
    createElement(tag) {
      const node = {
        tag,
        style: {},
        styles: [],
        remove() {
          const index = children.indexOf(node);
          if (index >= 0) {
            children.splice(index, 1);
          }
        },
      };
      // Every background the overlay paints, in order.
      let background = '';
      Object.defineProperty(node.style, 'background', {
        get: () => background,
        set: (value) => {
          background = value;
          node.styles.push(value);
        },
      });
      return node;
    },
  };
}

// Starts overlay.js and returns its repaint handler, the frames it asked for
// and the page it draws on.
function startOverlay({ withRepaint = true, withBody = true } = {}) {
  let repaint = null;
  const frames = [];
  const document = fakeDocument({ withBody });
  const modules = {
    __overlayLegacyRuntimeInputsUtils: { createRuntimeInputs: () => ({ nodes: {}, state: {}, constants: {} }) },
    __overlayLegacyRuntimeMediaFrameHandlersUtils: { createRuntimeMediaFrameHandlers: () => ({}) },
    __overlayLegacyRuntimePlaybackCountdownHandlersUtils: { createRuntimePlaybackCountdownHandlers: () => ({}) },
    __overlayLegacyRuntimeRenderHandlersUtils: { createRuntimeRenderHandlers: () => ({}) },
    __overlayLegacyBootstrapUtils: { bootstrapOverlay: async () => {} },
    __overlayLegacyPlaybackUtils: {},
    __overlayLegacyMediaOffsetUtils: {},
    __overlayCreatePlacementEditor: () => ({}),
    requestAnimationFrame: (callback) => frames.push(callback),
    livechatOverlay: {
      onPlacement() {},
      ...(withRepaint
        ? {
            onRepaint(handler) {
              repaint = handler;
            },
          }
        : {}),
    },
  };
  const run = new Function('window', 'document', 'HTMLElement', source);
  run(modules, document, class HTMLElement {});
  // Runs the frames the page asked for, as the browser would, one at a time.
  const drawAll = () => {
    let drawn = 0;
    while (frames.length > 0) {
      frames.shift()();
      drawn += 1;
      assert.ok(drawn < 100, 'a repaint ends');
    }
    return drawn;
  };
  return { repaint, frames, document, drawAll };
}

// Alpha of an `rgba(r, g, b, a)` colour.
function alpha(colour) {
  const match = /^rgba\(\s*\d+\s*,\s*\d+\s*,\s*\d+\s*,\s*([\d.]+)\s*\)$/.exec(colour);
  assert.ok(match, `an rgba colour: ${colour}`);
  return Number(match[1]);
}

test('the overlay answers the shell’s repaint request', () => {
  const overlay = startOverlay();
  assert.equal(typeof overlay.repaint, 'function', 'overlay.js subscribes to overlay://repaint');
});

test('a repaint draws frames that really change, then leaves nothing behind', () => {
  const overlay = startOverlay();
  overlay.repaint();
  assert.equal(overlay.document.body.children.length, 1, 'one pixel to draw on');
  const pixel = overlay.document.body.children[0];
  overlay.drawAll();
  // Each frame must differ from the one before, or the compositor has
  // nothing to draw and the GPU process stays idle.
  assert.ok(pixel.styles.length >= 2, 'at least two frames');
  for (let i = 1; i < pixel.styles.length; i += 1) {
    assert.notEqual(pixel.styles[i], pixel.styles[i - 1], `frame ${i} changes the pixel`);
  }
  assert.equal(overlay.document.body.children.length, 0, 'the pixel is gone once drawn');
});

test('the repaint pixel cannot be seen nor clicked', () => {
  const overlay = startOverlay();
  overlay.repaint();
  const pixel = overlay.document.body.children[0];
  overlay.drawAll();
  for (const colour of pixel.styles) {
    const a = alpha(colour);
    assert.ok(a > 0, 'not fully transparent: a transparent pixel draws nothing');
    assert.ok(a <= 0.01, `almost fully transparent: ${colour}`);
  }
  const css = pixel.style.cssText;
  assert.match(css, /position:\s*fixed/);
  const width = Number(/width:\s*(\d+)px/.exec(css)?.[1]);
  const height = Number(/height:\s*(\d+)px/.exec(css)?.[1]);
  assert.ok(width > 0 && width <= 2 && height > 0 && height <= 2, `a tiny pixel: ${css}`);
  assert.match(css, /pointer-events:\s*none/);
});

test('a repaint asked while one runs draws on the same pixel', () => {
  const overlay = startOverlay();
  overlay.repaint();
  overlay.repaint();
  assert.equal(overlay.document.body.children.length, 1);
  overlay.drawAll();
  assert.equal(overlay.document.body.children.length, 0);
  // Once done, the next request draws again.
  overlay.repaint();
  assert.equal(overlay.document.body.children.length, 1);
  assert.ok(overlay.drawAll() >= 2);
});

test('the bridge delivers the repaint event the shell emits', () => {
  const shellEvent = /pub const EVENT_REPAINT: &str = "([^"]+)";/.exec(eventsSource)?.[1];
  assert.ok(shellEvent, 'events.rs names the repaint event');
  const handlers = new Map();
  const callbacks = new Map();
  let nextId = 1;
  const window = {
    __TAURI_INTERNALS__: {
      invoke(command, args) {
        if (command === 'plugin:event|listen') {
          handlers.set(args.event, args.handler);
        }
        return Promise.resolve(nextId++);
      },
      transformCallback(callback) {
        const id = nextId++;
        callbacks.set(id, callback);
        return id;
      },
    },
  };
  const quiet = { error() {}, warn() {}, info() {}, debug() {} };
  new Function('window', 'console', bridgeSource)(window, quiet);
  let calls = 0;
  window.livechatOverlay.onRepaint(() => {
    calls += 1;
  });
  assert.ok(handlers.has(shellEvent), `onRepaint listens to ${shellEvent}`);
  callbacks.get(handlers.get(shellEvent))({ event: shellEvent, payload: null });
  assert.equal(calls, 1);
});

test('the dev mock emits repaint under each of its names', () => {
  const window = {};
  const quiet = { error() {}, warn() {}, info() {}, debug() {} };
  new Function('window', 'console', bridgeSource)(window, quiet);
  let calls = 0;
  window.livechatOverlay.onRepaint(() => {
    calls += 1;
  });
  for (const name of ['repaint', 'overlay:repaint', 'overlay://repaint']) {
    assert.equal(window.__bridgeMockEmit(name), 1, `${name} reaches onRepaint`);
  }
  assert.equal(calls, 3);
});

test('a page without body or without the repaint bridge still starts', () => {
  assert.doesNotThrow(() => startOverlay({ withRepaint: false }));
  const overlay = startOverlay({ withBody: false });
  assert.doesNotThrow(() => overlay.repaint());
  assert.equal(overlay.frames.length, 0);
});
