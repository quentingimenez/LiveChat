# `tools/visual/` — régression visuelle

Captures Playwright (`toHaveScreenshot`) des vues principales, comparées pixel à
pixel aux références versionnées de `tests/__screenshots__/` :

| Spec | Vues | Données |
| --- | --- | --- |
| `tests/board.spec.ts` | board de l'overlay : liste des médias (thèmes sombre et clair), soundboard, file d'attente | shell Tauri simulé, `apps/lc-overlay/dev/board-mock.html` (rôle admin, vignettes SVG générées) |
| `tests/admin.spec.ts` | console d'admin : connexion, tableau de bord, guildes, vue d'ensemble d'une guilde, rôles et droits | dist construit (`apps/lc-admin-web/dist`), API simulée par `page.route` avec `apps/lc-admin-web/src/test-fixtures.ts` |

`serve.mjs` sert les deux sur un seul port (39419) : la console sous `/admin/`,
comme lc-server, et `apps/lc-overlay` à la racine. Le comportement contre le vrai
serveur reste couvert par `apps/lc-admin-web/e2e`, l'exploration aléatoire par
`tools/bombadil`.

## Ce qui rend les captures stables

- **Système** : les références sont des captures Linux (Ubuntu 24.04, Chromium
  de `@playwright/test` 1.65.1). La CI (`visual.yml`, `ubuntu-24.04`) et l'espace
  Coder les reproduisent ; Windows non, et la config refuse de s'y lancer.
- **Polices** : les familles Windows des feuilles de style (Segoe UI, Cascadia
  Mono, Consolas, Segoe UI Emoji) sont redirigées vers Liberation Sans/Mono et
  Noto Color Emoji, installées par `playwright install --with-deps` ; un test
  échoue tout de suite si elles manquent (`tests/stable.ts`).
- **Heure** : `Date.now()` est figé au 15/11/2026 12:00 UTC (dates relatives,
  données du mock calculées depuis maintenant).
- **Mouvement** : animations et transitions coupées, curseur masqué,
  `prefers-reduced-motion`, capture prise quand squelettes et zones
  `aria-busy` ont disparu.
- **Tolérance** : 0,1 % des pixels (l'anticrénelage), aucune relance : une
  capture instable est un défaut à corriger.

## Lancer

Toujours dans Coder (ou en CI), depuis la racine du dépôt :

```sh
projet run 'cd apps/lc-admin-web && npm ci && npm run build && cd ../../tools/visual && npm ci && npx playwright install chromium && npm test'
```

Un changement d'interface voulu : regarder le diff, puis régénérer les
références et les rapatrier dans le commit :

```sh
projet run '… && npm run update'
scp -r livechat.coder:<copie>/tools/visual/tests/__screenshots__ tools/visual/tests/
```

(`<copie>` est le chemin de la dernière ligne de `projet run`.) En CI, un échec
publie l'artefact `visual-report` : pour chaque vue, la référence, la capture
et le diff.

Autres commandes : `npm run typecheck` (`tsc --noEmit`), `npm run unit` (tests
`node:test` du serveur statique, `serve.test.mjs`).
