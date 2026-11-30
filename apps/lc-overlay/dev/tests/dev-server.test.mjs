// Guards the dev harness server: a <video> served without HTTP Range is not
// seekable, so the board player bar would silently do nothing in the harness.
// These tests pin the 206/Content-Range contract and the path traversal guard.

import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';

import { createStaticServer, parseRange } from '../serve.mjs';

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
