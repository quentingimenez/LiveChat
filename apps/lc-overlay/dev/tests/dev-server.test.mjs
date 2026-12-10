// Guards the dev harness server: a <video> served without HTTP Range is not
// seekable, so the board player bar would silently do nothing in the harness.
// These tests pin the 206/Content-Range contract and the path traversal guard.
//
// They also pin the window policy: the harness serves its pages under the
// Content-Security-Policy of the real overlay window (`app.security.csp` of
// tauri.conf.json), so a feature that the window blocks (the montage preview's
// fetch(blob:) without `blob:` in connect-src) also fails in the harness
// instead of working there and breaking in the app.

import assert from 'node:assert/strict';
import { mkdtemp, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { createStaticServer, parseRange } from '../serve.mjs';

const OVERLAY = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const DEV = path.join(OVERLAY, 'dev');

/** The policy of the overlay window, straight from the Tauri config. */
async function windowPolicy() {
  const config = JSON.parse(await readFile(path.join(OVERLAY, 'tauri.conf.json'), 'utf8'));
  return config.app.security.csp;
}

/** Starts `server` on a free loopback port, runs `body(base)`, then closes it. */
async function serving(server, body) {
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    return await body(`http://127.0.0.1:${server.address().port}`);
  } finally {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
}

test('parseRange understands bounded, open and suffix ranges', () => {
  assert.deepEqual(parseRange('bytes=10-19', 100), { start: 10, end: 19 });
  assert.deepEqual(parseRange('bytes=90-', 100), { start: 90, end: 99 });
  assert.deepEqual(parseRange('bytes=-10', 100), { start: 90, end: 99 });
  assert.deepEqual(parseRange('bytes=90-500', 100), { start: 90, end: 99 });
});

test('parseRange rejects unsatisfiable ranges and ignores multi-range', () => {
  assert.deepEqual(parseRange('bytes=100-', 100), { invalid: true });
  assert.deepEqual(parseRange('bytes=20-10', 100), { invalid: true });
  assert.deepEqual(parseRange('bytes=-0', 100), { invalid: true });
  assert.equal(parseRange('bytes=0-1,4-5', 100), null);
  assert.equal(parseRange(undefined, 100), null);
});

test('static server answers a video range with 206 and the exact bytes', async () => {
  const root = await mkdtemp(path.join(tmpdir(), 'lc-dev-server-'));
  const body = Buffer.from(Array.from({ length: 100 }, (_, index) => index));
  await writeFile(path.join(root, 'clip.mp4'), body);
  const server = createStaticServer({ root });
  try {
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const { port } = server.address();
    const base = `http://127.0.0.1:${port}`;

    const full = await fetch(`${base}/clip.mp4`);
    assert.equal(full.status, 200);
    assert.equal(full.headers.get('accept-ranges'), 'bytes');
    assert.equal(full.headers.get('content-type'), 'video/mp4');
    assert.deepEqual(Buffer.from(await full.arrayBuffer()), body);

    const partial = await fetch(`${base}/clip.mp4`, {
      headers: { Range: 'bytes=10-19' },
    });
    assert.equal(partial.status, 206);
    assert.equal(partial.headers.get('content-range'), 'bytes 10-19/100');
    assert.equal(partial.headers.get('content-length'), '10');
    assert.deepEqual(Buffer.from(await partial.arrayBuffer()), body.subarray(10, 20));

    const suffix = await fetch(`${base}/clip.mp4`, { headers: { Range: 'bytes=-5' } });
    assert.equal(suffix.status, 206);
    assert.deepEqual(Buffer.from(await suffix.arrayBuffer()), body.subarray(95));

    const bad = await fetch(`${base}/clip.mp4`, { headers: { Range: 'bytes=100-' } });
    assert.equal(bad.status, 416);
    assert.equal(bad.headers.get('content-range'), 'bytes */100');
  } finally {
    await new Promise((resolve) => server.close(resolve));
    await rm(root, { recursive: true, force: true });
  }
});

test('static server refuses to escape its root', async () => {
  const root = await mkdtemp(path.join(tmpdir(), 'lc-dev-server-'));
  await writeFile(path.join(root, 'ok.txt'), 'ok');
  const server = createStaticServer({ root });
  try {
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const { port } = server.address();
    const escaped = await fetch(`http://127.0.0.1:${port}/..%2fpackage.json`);
    assert.equal(escaped.status, 404);
    const inside = await fetch(`http://127.0.0.1:${port}/ok.txt`);
    assert.equal(inside.status, 200);
    assert.equal(await inside.text(), 'ok');
  } finally {
    await new Promise((resolve) => server.close(resolve));
    await rm(root, { recursive: true, force: true });
  }
});

test('harness pages carry exactly the policy of the overlay window', async () => {
  const policy = await windowPolicy();
  assert.match(policy, /script-src 'self'/, 'tauri.conf.json must hold a real window policy');
  await serving(createStaticServer(), async (base) => {
    const page = await fetch(`${base}/dev/board-mock.html`);
    assert.equal(page.status, 200);
    assert.equal(page.headers.get('content-security-policy'), policy);

    const head = await fetch(`${base}/dev/board-mock.html`, { method: 'HEAD' });
    assert.equal(head.headers.get('content-security-policy'), policy);

    const partial = await fetch(`${base}/dev/board-mock.html`, { headers: { Range: 'bytes=0-9' } });
    assert.equal(partial.status, 206);
    assert.equal(partial.headers.get('content-security-policy'), policy);
  });

  // The policy belongs to the overlay window, not to the served folder.
  const root = await mkdtemp(path.join(tmpdir(), 'lc-dev-server-'));
  try {
    await writeFile(path.join(root, 'page.html'), '<!DOCTYPE html><title>x</title>');
    await serving(createStaticServer({ root }), async (base) => {
      const page = await fetch(`${base}/page.html`);
      assert.equal(page.headers.get('content-security-policy'), policy);
    });
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('scripts, styles and media are served without a policy of their own', async () => {
  await serving(createStaticServer(), async (base) => {
    for (const asset of ['/dev/board-mock.js', '/web/app/app.css', '/dev/fixtures/sample.mp4']) {
      const response = await fetch(`${base}${asset}`);
      assert.equal(response.status, 200, asset);
      assert.equal(response.headers.get('content-security-policy'), null, asset);
      await response.arrayBuffer();
    }
    const missing = await fetch(`${base}/dev/nothing-here.html`);
    assert.equal(missing.status, 404);
    assert.equal(missing.headers.get('content-security-policy'), null);
  });
});

test('an edited window policy applies on the next page load', async () => {
  const root = await mkdtemp(path.join(tmpdir(), 'lc-dev-server-'));
  const tauriConfig = path.join(root, 'tauri.conf.json');
  const writePolicy = (csp) =>
    writeFile(tauriConfig, JSON.stringify({ app: { security: { csp } } }));
  try {
    await writeFile(path.join(root, 'page.html'), '<!DOCTYPE html><title>x</title>');
    await writePolicy("default-src 'self'; connect-src 'self'");
    await serving(createStaticServer({ root, tauriConfig }), async (base) => {
      const before = await fetch(`${base}/page.html`);
      assert.equal(before.headers.get('content-security-policy'), "default-src 'self'; connect-src 'self'");
      // A reload must reach the server again to pick the new policy up.
      assert.equal(before.headers.get('cache-control'), 'no-store');

      await writePolicy("default-src 'self'; connect-src 'self' blob:");
      const after = await fetch(`${base}/page.html`);
      assert.equal(after.headers.get('content-security-policy'), "default-src 'self'; connect-src 'self' blob:");
    });
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('a page is refused rather than served without the window policy', async () => {
  const root = await mkdtemp(path.join(tmpdir(), 'lc-dev-server-'));
  const tauriConfig = path.join(root, 'tauri.conf.json');
  try {
    await writeFile(path.join(root, 'page.html'), '<!DOCTYPE html><title>x</title>');
    await writeFile(path.join(root, 'app.js'), 'void 0;');
    // [label, tauri.conf.json content (null: no file), what the page must say]
    const configs = [
      ['no csp', JSON.stringify({ app: { security: {} } }), /absent/],
      ['no security', JSON.stringify({ app: {} }), /absent/],
      ['no app', JSON.stringify({}), /absent/],
      ['null config', 'null', /absent/],
      ['empty csp', JSON.stringify({ app: { security: { csp: '  ' } } }), /absent/],
      ['csp as an object', JSON.stringify({ app: { security: { csp: { 'default-src': "'self'" } } } }), /absent/],
      ['broken json', '{ "app": ', /illisible/],
      ['missing file', null, /illisible.*ENOENT/],
    ];
    for (const [label, content, cause] of configs) {
      await rm(tauriConfig, { force: true });
      if (content !== null) {
        await writeFile(tauriConfig, content);
      }
      await serving(createStaticServer({ root, tauriConfig }), async (base) => {
        const page = await fetch(`${base}/page.html`);
        assert.equal(page.status, 500, label);
        assert.equal(page.headers.get('content-security-policy'), null, label);
        // Plain text: the error must not itself be a document without the policy.
        assert.equal(page.headers.get('content-type'), 'text/plain; charset=utf-8', label);
        const body = await page.text();
        assert.match(body, /app\.security\.csp/, label);
        assert.match(body, cause, label);

        const script = await fetch(`${base}/app.js`);
        assert.equal(script.status, 200, label);
        assert.equal(await script.text(), 'void 0;', label);
      });
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('harness pages only use what script-src \'self\' allows, from files that exist', async () => {
  const pages = (await readdir(DEV)).filter((name) => name.endsWith('.html'));
  assert.ok(pages.includes('board-mock.html') && pages.includes('bridge-test.html'), pages.join(', '));
  for (const name of pages) {
    const html = await readFile(path.join(DEV, name), 'utf8');
    const tags = html.match(/<[a-z][^>]*>/gi) ?? [];
    for (const tag of tags.filter((candidate) => /^<script\b/i.test(candidate))) {
      const src = /\ssrc\s*=\s*"([^"]+)"/i.exec(tag)?.[1];
      assert.ok(src, `${name}: inline <script> is blocked by script-src 'self': ${tag}`);
      assert.doesNotMatch(src, /^(?:[a-z]+:|\/\/)/i, `${name}: ${src} is not served by the harness`);
      const file = path.resolve(DEV, src);
      assert.ok((await stat(file).catch(() => null))?.isFile(), `${name}: ${src} does not exist`);
    }
    for (const tag of tags) {
      assert.doesNotMatch(tag, /\son[a-z]+\s*=/i, `${name}: inline handler blocked by script-src 'self': ${tag}`);
      assert.doesNotMatch(tag, /=\s*"javascript:/i, `${name}: javascript: URL blocked: ${tag}`);
    }
  }
});
