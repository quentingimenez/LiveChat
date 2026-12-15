// Serveur statique des tests de régression visuelle.
//
// Un seul port pour deux arbres :
// - `/admin/…` : la console construite (`apps/lc-admin-web/dist`, `npm run
//   build`), à l'adresse où lc-server la sert ; `/admin/` donne `index.html`.
//   L'API n'est jamais servie ici : les specs la simulent avec `page.route`.
// - tout le reste : `apps/lc-overlay`, pour `dev/board-mock.html`, qui charge
//   `../web/app/main.js` avec le shell Tauri simulé.
//
// Les fichiers sont lus par le serveur de Bombadil (tools/bombadil), qui répond
// 404 au lieu de mourir quand un fichier disparaît pendant la lecture.

import { createServer } from 'node:http';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createStaticServer } from '../bombadil/static-server.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '..', '..');

export const OVERLAY_ROOT = join(repo, 'apps', 'lc-overlay');
export const ADMIN_ROOT = join(repo, 'apps', 'lc-admin-web', 'dist');

/**
 * Arbre et chemin servis pour une URL demandée : `{ tree: 'admin' | 'overlay', path }`.
 * Les répertoires de la console (`/admin`, `/admin/`) donnent son `index.html`.
 */
export function routeRequest(url) {
  const parsed = new URL(url, 'http://localhost');
  const pathname = parsed.pathname;
  if (pathname === '/admin' || pathname.startsWith('/admin/')) {
    let path = pathname.slice('/admin'.length) || '/';
    if (path.endsWith('/')) {
      path += 'index.html';
    }
    return { tree: 'admin', path: path + parsed.search };
  }
  return { tree: 'overlay', path: pathname + parsed.search };
}

export function createVisualServer({ overlayRoot = OVERLAY_ROOT, adminRoot = ADMIN_ROOT } = {}) {
  const trees = {
    overlay: createStaticServer({ root: overlayRoot }),
    admin: createStaticServer({ root: adminRoot }),
  };
  return createServer((request, response) => {
    const { tree, path } = routeRequest(request.url ?? '/');
    request.url = path;
    trees[tree].emit('request', request, response);
  });
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const port = Number(process.env.LC_VISUAL_PORT ?? 39419); // fixé par playwright.config.ts
  const server = createVisualServer();
  server.listen(port, '127.0.0.1', () => {
    console.log(`visual: http://127.0.0.1:${port}/ (overlay) et /admin/ (console)`);
  });
  for (const signal of ['SIGINT', 'SIGTERM']) {
    process.on(signal, () => server.close(() => process.exit(0)));
  }
}
