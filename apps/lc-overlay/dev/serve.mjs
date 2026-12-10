// Static server for the board/dev harness. Unlike `python -m http.server`, it
// answers HTTP Range requests: a <video> served without them is not seekable,
// which makes the player bar unusable in the harness.
//
// HTML pages are served under the Content-Security-Policy of the real overlay
// window, read from `app.security.csp` of tauri.conf.json on every page load:
// a feature the window blocks must fail in the harness too, not only in the
// app. Scripts, styles and media get no header: a document follows its page's.
//
// Usage: node apps/lc-overlay/dev/serve.mjs [--port 8765] [--root <dir>]
// Root defaults to apps/lc-overlay (the parent of this file's directory).
//
// Exported for dev-server.test.mjs: `createStaticServer` starts nothing by
// itself; it returns a Node http.Server that can listen on port 0.

import { createReadStream } from 'node:fs';
import { readFile, stat } from 'node:fs/promises';
import { createServer } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const TAURI_CONFIG = path.join(HERE, '..', 'tauri.conf.json');

const MIME_TYPES = new Map([
  ['.html', 'text/html; charset=utf-8'],
  ['.js', 'text/javascript; charset=utf-8'],
  ['.mjs', 'text/javascript; charset=utf-8'],
  ['.css', 'text/css; charset=utf-8'],
  ['.json', 'application/json; charset=utf-8'],
  ['.svg', 'image/svg+xml'],
  ['.png', 'image/png'],
  ['.jpg', 'image/jpeg'],
  ['.jpeg', 'image/jpeg'],
  ['.webp', 'image/webp'],
  ['.gif', 'image/gif'],
  ['.ico', 'image/x-icon'],
  ['.mp4', 'video/mp4'],
  ['.webm', 'video/webm'],
  ['.mov', 'video/quicktime'],
  ['.mp3', 'audio/mpeg'],
  ['.m4a', 'audio/mp4'],
  ['.aac', 'audio/aac'],
  ['.wav', 'audio/wav'],
  ['.ogg', 'audio/ogg'],
  ['.vtt', 'text/vtt; charset=utf-8'],
  ['.woff2', 'font/woff2'],
]);

/** Parses a single `bytes=` Range header. Returns `null` when absent or when
 * the header asks for something this small harness does not implement
 * (multiple ranges), so the caller can fall back to a 200. */
export function parseRange(header, size) {
  if (typeof header !== 'string') {
    return null;
  }
  const match = /^bytes=(\d*)-(\d*)$/.exec(header.trim());
  if (!match) {
    return null;
  }
  const [, rawStart, rawEnd] = match;
  if (rawStart === '' && rawEnd === '') {
    return null;
  }
  let start;
  let end;
  if (rawStart === '') {
    // Suffix range: the last N bytes.
    const length = Number(rawEnd);
    if (!Number.isSafeInteger(length) || length <= 0) {
      return { invalid: true };
    }
    start = Math.max(0, size - length);
    end = size - 1;
  } else {
    start = Number(rawStart);
    end = rawEnd === '' ? size - 1 : Number(rawEnd);
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end)) {
      return { invalid: true };
    }
  }
  if (start < 0 || end < start || start >= size) {
    return { invalid: true };
  }
  return { start, end: Math.min(end, size - 1) };
}

/** Reads the policy of the overlay window (`app.security.csp`). Throws when
 * the config has none, so that no page goes out without it. */
async function readWindowPolicy(tauriConfig) {
  let config;
  try {
    config = JSON.parse(await readFile(tauriConfig, 'utf8'));
  } catch (error) {
    throw new Error(`app.security.csp illisible dans ${tauriConfig} : ${error.message}`);
  }
  const policy = config?.app?.security?.csp;
  if (typeof policy !== 'string' || policy.trim() === '') {
    throw new Error(`app.security.csp absent de ${tauriConfig} (chaîne attendue)`);
  }
  return policy;
}

function contentType(file) {
  return MIME_TYPES.get(path.extname(file).toLowerCase()) ?? 'application/octet-stream';
}

function resolveInside(root, pathname) {
  let decoded;
  try {
    decoded = decodeURIComponent(pathname);
  } catch {
    return null;
  }
  const target = path.resolve(root, `.${decoded}`);
  const prefix = root.endsWith(path.sep) ? root : `${root}${path.sep}`;
  return target === root || target.startsWith(prefix) ? target : null;
}

/**
 * Builds the static server. `root` is the directory served at `/`.
 * `cacheControl` defaults to `no-store` so a reload always sees the latest JS.
 * `tauriConfig` is the file whose `app.security.csp` covers the HTML pages; it
 * defaults to the overlay's tauri.conf.json whatever `root` is.
 */
export function createStaticServer({
  root,
  cacheControl = 'no-store',
  tauriConfig = TAURI_CONFIG,
} = {}) {
  const base = path.resolve(root ?? path.join(HERE, '..'));
  return createServer(async (request, response) => {
    response.setHeader('Cache-Control', cacheControl);
    if (request.method !== 'GET' && request.method !== 'HEAD') {
      response.writeHead(405, { Allow: 'GET, HEAD' });
      response.end();
      return;
    }
    let pathname;
    try {
      pathname = new URL(request.url ?? '/', 'http://localhost').pathname;
    } catch {
      response.writeHead(400);
      response.end();
      return;
    }
    const file = resolveInside(base, pathname);
    if (!file) {
      response.writeHead(404);
      response.end('Not found');
      return;
    }
    let info;
    try {
      info = await stat(file);
    } catch {
      response.writeHead(404);
      response.end('Not found');
      return;
    }
    if (!info.isFile()) {
      response.writeHead(404);
      response.end('Not found');
      return;
    }
    const type = contentType(file);
    if (type.startsWith('text/html')) {
      try {
        response.setHeader('Content-Security-Policy', await readWindowPolicy(tauriConfig));
      } catch (error) {
        response.writeHead(500, { 'Content-Type': 'text/plain; charset=utf-8' });
        response.end(error.message);
        return;
      }
    }
    response.setHeader('Content-Type', type);
    response.setHeader('Accept-Ranges', 'bytes');
    const range = parseRange(request.headers.range, info.size);
    if (range?.invalid) {
      response.writeHead(416, { 'Content-Range': `bytes */${info.size}` });
      response.end();
      return;
    }
    if (range) {
      const length = range.end - range.start + 1;
      response.writeHead(206, {
        'Content-Range': `bytes ${range.start}-${range.end}/${info.size}`,
        'Content-Length': length,
      });
      if (request.method === 'HEAD') {
        response.end();
        return;
      }
      createReadStream(file, { start: range.start, end: range.end })
        .on('error', () => response.destroy())
        .pipe(response);
      return;
    }
    response.writeHead(200, { 'Content-Length': info.size });
    if (request.method === 'HEAD') {
      response.end();
      return;
    }
    createReadStream(file)
      .on('error', () => response.destroy())
      .pipe(response);
  });
}

function parseArgs(argv) {
  const options = { port: 8765, root: path.join(HERE, '..') };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === '--port') {
      options.port = Number(argv[index + 1]);
      index += 1;
    } else if (arg === '--root') {
      options.root = path.resolve(argv[index + 1]);
      index += 1;
    } else if (arg === '--help' || arg === '-h') {
      options.help = true;
    } else {
      options.error = `Option inconnue : ${arg}`;
    }
  }
  return options;
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const options = parseArgs(process.argv.slice(2));
  if (options.help) {
    console.log('Usage: node apps/lc-overlay/dev/serve.mjs [--port 8765] [--root <dir>]');
    process.exit(0);
  }
  if (options.error || !Number.isSafeInteger(options.port) || options.port < 0) {
    console.error(options.error ?? `Port invalide : ${options.port}`);
    process.exit(2);
  }
  const server = createStaticServer({ root: options.root });
  server.listen(options.port, '127.0.0.1', () => {
    const { port } = server.address();
    console.log(`Harnais board : http://127.0.0.1:${port}/dev/board-mock.html?media`);
  });
}
