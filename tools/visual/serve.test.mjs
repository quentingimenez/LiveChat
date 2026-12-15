// Protège le serveur des tests visuels (serve.mjs) : la console construite est
// servie sous /admin/ comme par lc-server, le board simulé à la racine, et une
// URL ne sort jamais de l'arbre choisi.

import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, describe, it } from 'node:test';
import { createVisualServer, routeRequest } from './serve.mjs';

describe('routeRequest', () => {
  it('sert index.html de la console pour /admin et /admin/', () => {
    assert.deepEqual(routeRequest('/admin'), { tree: 'admin', path: '/index.html' });
    assert.deepEqual(routeRequest('/admin/'), { tree: 'admin', path: '/index.html' });
  });

  it('retire le préfixe /admin des fichiers de la console', () => {
    assert.deepEqual(routeRequest('/admin/assets/index-abc.js'), {
      tree: 'admin',
      path: '/assets/index-abc.js',
    });
  });

  it('laisse le reste à l’overlay, requête comprise', () => {
    assert.deepEqual(routeRequest('/dev/board-mock.html?role=guest'), {
      tree: 'overlay',
      path: '/dev/board-mock.html?role=guest',
    });
  });

  it('ne confond pas un chemin qui commence seulement par « admin »', () => {
    assert.equal(routeRequest('/administration.html').tree, 'overlay');
  });
});

describe('createVisualServer', () => {
  let root;
  let server;
  let base;

  before(async () => {
    root = mkdtempSync(join(tmpdir(), 'lc-visual-'));
    mkdirSync(join(root, 'overlay', 'dev'), { recursive: true });
    mkdirSync(join(root, 'admin'), { recursive: true });
    writeFileSync(join(root, 'overlay', 'dev', 'page.html'), 'overlay');
    writeFileSync(join(root, 'admin', 'index.html'), 'console');
    writeFileSync(join(root, 'secret.txt'), 'hors des arbres');
    server = createVisualServer({ overlayRoot: join(root, 'overlay'), adminRoot: join(root, 'admin') });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    base = `http://127.0.0.1:${server.address().port}`;
  });

  after(() => {
    server.close();
    rmSync(root, { recursive: true, force: true });
  });

  it('sert chaque arbre à son adresse', async () => {
    assert.equal(await (await fetch(`${base}/dev/page.html?x=1`)).text(), 'overlay');
    assert.equal(await (await fetch(`${base}/admin/`)).text(), 'console');
  });

  it('répond 404 à un fichier absent ou hors de l’arbre', async () => {
    assert.equal((await fetch(`${base}/admin/absent.js`)).status, 404);
    assert.equal((await fetch(`${base}/admin/%2e%2e/secret.txt`)).status, 404);
    assert.equal((await fetch(`${base}/%2e%2e/secret.txt`)).status, 404);
  });
});
