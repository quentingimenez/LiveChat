// Errors of a page must reach the log file of the PC, through the shell
// commands `overlay_log` (file only) and `overlay_report_error` (file, then
// the server as before): errors thrown in a bridge listener, uncaught errors,
// console errors, media element errors and stalls.
// The real `web/bridge.js`, `web/renderer-errors.js` and overlay `index.js`
// run here, against a recorded Tauri `invoke`.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const bridgeSource = readFileSync(new URL('../../web/bridge.js', import.meta.url), 'utf8');
const errorsSource = readFileSync(new URL('../../web/renderer-errors.js', import.meta.url), 'utf8');

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

// Loads the two classic scripts of a page, in the order of its HTML.
function startPage({ tauri = true, invokeFails = false } = {}) {
  const invokes = [];
  const warnings = [];
  const callbacks = new Map();
  const eventHandlers = new Map();
  const windowListeners = new Map();
  let nextId = 1;
  const window = {
    addEventListener: (type, listener) => windowListeners.set(type, listener),
  };
  if (tauri) {
    window.__TAURI_INTERNALS__ = {
      invoke(command, args) {
        if (command === 'plugin:event|listen') {
          eventHandlers.set(args.event, args.handler);
          return Promise.resolve(nextId++);
        }
        invokes.push({ command, payload: args?.payload });
        return invokeFails ? Promise.reject(new Error('ipc closed')) : Promise.resolve(undefined);
      },
      transformCallback(callback) {
        const id = nextId++;
        callbacks.set(id, callback);
        return id;
      },
    };
  }
  const console = {
    error() {},
    warn: (...parts) => warnings.push(parts.join(' ')),
    info() {},
    debug() {},
  };
  new Function('window', 'console', bridgeSource)(window, console);
  new Function('window', 'console', errorsSource)(window, console);
  return {
    bridge: window.livechatOverlay,
    console,
    invokes,
    warnings,
    sent: (command) => invokes.filter((entry) => entry.command === command).map((entry) => entry.payload),
    emit: (event, payload) => callbacks.get(eventHandlers.get(event))({ event, payload }),
    dispatch: (type, event) => windowListeners.get(type)(event),
  };
}

test('une erreur dans un écouteur du bridge est signalée avec son événement, son job et sa pile', async () => {
  const page = startPage();
  page.bridge.onStop(() => {
    throw new Error('stop handler broke');
  });
  page.emit('overlay://stop', { jobId: 'job-42', reason: 'user' });
  await settle();

  const reports = page.sent('overlay_report_error');
  assert.equal(reports.length, 1);
  assert.equal(reports[0].code, 'renderer_console_error');
  assert.match(reports[0].message, /listener overlay:\/\/stop jobId=job-42 /);
  assert.match(reports[0].message, /Error: stop handler broke/);
  // The stack says where it broke, not only what.
  assert.match(reports[0].message, /page-error-log\.test\.mjs:\d+/);
  assert.deepEqual(page.sent('overlay_log'), []);
});

test('un écouteur en erreur sans job ne nomme aucun job, et l’écouteur suivant est servi', async () => {
  const page = startPage();
  const seen = [];
  page.bridge.onSettings(() => {
    throw 'plain string';
  });
  page.bridge.onPlay((payload) => seen.push(payload.jobId));
  page.emit('overlay://settings', { volume: 1 });
  page.emit('overlay://play', { jobId: 'job-1' });
  await settle();

  const [report] = page.sent('overlay_report_error');
  assert.match(report.message, /listener overlay:\/\/settings en erreur : plain string/);
  assert.doesNotMatch(report.message, /jobId=/);
  assert.deepEqual(seen, ['job-1']);
});

test('au-delà des 20 erreurs relayées au serveur, les suivantes vont encore au journal', async () => {
  const page = startPage();
  page.bridge.onStop(() => {
    throw new Error('again');
  });
  for (let index = 0; index < 25; index += 1) {
    page.emit('overlay://stop', { jobId: `job-${index}` });
  }
  await settle();

  // What the server receives does not change: 20 lines per page load.
  assert.equal(page.sent('overlay_report_error').length, 20);
  const fileOnly = page.sent('overlay_log');
  assert.equal(fileOnly.length, 5);
  assert.equal(fileOnly[0].level, 'error');
  assert.equal(fileOnly[0].code, 'renderer_console_error');
  assert.match(fileOnly[0].message, /jobId=job-20 /);
  assert.match(fileOnly[4].message, /jobId=job-24 /);
});

test('un message de console trop long est borné avant de partir', async () => {
  const page = startPage();
  for (let index = 0; index < 21; index += 1) {
    page.console.error('x'.repeat(5000));
  }
  await settle();
  assert.equal(page.sent('overlay_report_error')[0].message.length, 1000);
  assert.equal(page.sent('overlay_log')[0].message.length, 1000);
});

test('une erreur non capturée et une promesse rejetée sont toujours signalées', async () => {
  const page = startPage();
  page.dispatch('error', { message: 'boom', filename: 'http://tauri.localhost/overlay.js', lineno: 12 });
  page.dispatch('unhandledrejection', { reason: new Error('rejected') });
  await settle();

  const reports = page.sent('overlay_report_error');
  assert.deepEqual(reports[0], {
    code: 'renderer_uncaught_error',
    message: 'boom [http://tauri.localhost/overlay.js:12]',
  });
  assert.equal(reports[1].code, 'renderer_unhandled_rejection');
  assert.match(reports[1].message, /Error: rejected/);
});

test('log écrit une ligne par la commande overlay_log et ne rejette jamais', async () => {
  const page = startPage();
  const line = { level: 'warn', code: 'media_diagnostic', message: 'stalled' };
  assert.equal(await page.bridge.log(line), undefined);
  assert.deepEqual(page.sent('overlay_log'), [line]);

  const broken = startPage({ invokeFails: true });
  assert.equal(await broken.bridge.log(line), undefined);
  assert.equal(await broken.bridge.log('not an object'), undefined);
  assert.deepEqual(broken.sent('overlay_log'), [line, {}]);
});

test('hors Tauri, log est une commande connue qui ne fait rien', async () => {
  const page = startPage({ tauri: false });
  assert.equal(await page.bridge.log({ level: 'error', message: 'mock' }), undefined);
  assert.deepEqual(
    page.warnings.filter((warning) => warning.includes('commande inconnue')),
    [],
  );
});

test('les erreurs et blocages d’un élément média vont au journal, sans signature', async () => {
  const logged = [];
  const warned = [];
  globalThis.window = {
    location: { href: 'http://tauri.localhost/overlay.html' },
    livechatOverlay: { log: (payload) => logged.push(payload) },
  };
  globalThis.document = { createElement: () => ({}), body: { appendChild() {} } };
  globalThis.HTMLElement = class {};
  globalThis.HTMLMediaElement = class extends globalThis.HTMLElement {};
  globalThis.fetch = async () => ({ status: 403, body: null });
  const realWarn = console.warn;
  console.warn = (message) => warned.push(message);
  try {
    await import('../../web/dist/renderer/overlay/index.js');
    const listeners = new Map();
    const video = new globalThis.HTMLMediaElement();
    video.addEventListener = (type, listener) => listeners.set(type, listener);
    video.error = { code: 3 };
    video.readyState = 2;
    video.networkState = 2;
    globalThis.window.__overlayLegacyDiagnosticsUtils.attachMediaDiagnostics(video, {
      mediaUrl: 'https://api.example.test/overlay/media/a1?clientId=c1&exp=1790000000&sig=deadbeef',
      mediaKind: 'video',
      jobId: 'job-9',
    });
    listeners.get('stalled')();
    listeners.get('error')();
    await settle();
  } finally {
    console.warn = realWarn;
  }

  assert.equal(logged.length, 3);
  for (const line of logged) {
    assert.equal(line.level, 'warn');
    assert.equal(line.code, 'media_diagnostic');
    assert.match(line.message, /jobId=job-9 kind=video/);
    assert.doesNotMatch(line.message, /deadbeef/);
    assert.match(line.message, /url=https:\/\/api\.example\.test\/overlay\/media\/a1\?/);
  }
  assert.match(logged[0].message, /Media element stalled .*readyState=2/);
  assert.match(logged[1].message, /Media element error .*MEDIA_ERR_DECODE/);
  assert.match(logged[2].message, /Media probe \(stalled\) .*status=403 hint=auth_failed/);
  // The console keeps the same lines for the dev tools.
  assert.deepEqual(warned, logged.map((line) => line.message));
});
