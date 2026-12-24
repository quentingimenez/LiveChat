# Instructions agents — LiveChat

Dépôt personnel de l'utilisateur (`quentingimenez/LiveChat`). Ces consignes valent
pour tout agent et sous-agent qui travaille ici. Une instruction explicite de la
demande en cours l'emporte (« commit sur cette branche », « ouvre la PR sans
attendre », « ne merge pas ») ; le défaut reste le flux complet.

## Flux : branche → go → PR → CI verte → merge

`main` est protégée : `ci-gate` (qui attend tous les checks de la PR) et
`versions & release tooling` sont requis, en mode strict.

1. **Branche** depuis `origin/main` à jour : `feat/`, `fix/`, `docs/`, `chore/`,
   `test/` ou `release/<composant>-<version>`. Une par demande de l'utilisateur, pas
   par sous-tâche ; si sa PR est déjà ouverte, continuer sa branche.
2. **Commits conventionnels en anglais** (commitlint, `.husky/commit-msg`) : en-tête
   d'une ligne, corps facultatif pour le pourquoi ou la preuve d'un sabotage.
   Committer seulement les changements de la tâche.
3. **Montrer le résultat et attendre le « go » explicite avant toute PR** : fichiers
   touchés et diff (ou ses points clés), tests ajoutés, commandes lancées avec leur
   résultat, et pour un changement visuel une capture avant/après et la page ouverte
   (voir « Navigateur »). Corrections demandées : même branche, puis nouvelle
   présentation.
4. **PR** vers `main`, jamais en brouillon sans demande. Corps en français avec
   `## Problème`, `## Correctif`, `## Tests`.
5. **Suivre la PR soi-même jusqu'au merge**, sans attendre une relance :
   `gh pr checks --watch` en arrière-plan. Ne jamais activer « Auto-fix » : il ne
   réveille pas l'agent quand tout est vert.
   - Check rouge : corriger sur la même branche, pousser, revérifier. CI bloquée par
     l'infrastructure : le dire et attendre.
   - `mergeStateStatus` = `BEHIND` (le mode strict bloque le merge) ou conflit : rebaser
     sur `origin/main`, relancer les tests concernés, puis
     `git push --force-with-lease`, sur sa propre branche seulement.
6. **Merger** quand tout est vert, sans redemander : `gh pr merge <numéro> --merge`.
   Merge commit, comme l'historique ; jamais `--admin`. GitHub supprime la branche
   distante.
7. **Après le merge** : mettre `main` à jour, supprimer la branche locale, fermer ses
   onglets, et donner l'URL de la PR, l'état des checks et le commit de merge.

PR d'un autre agent : ne pas la merger ni réécrire sa branche sans demande.
Release : suivre `.claude/skills/release/SKILL.md`, dans ce même flux ; le « go » de
release reste celui de l'utilisateur.

## Navigateur

- **Montrer un rendu à l'utilisateur** (changement visuel, prototype) ou agir dans une
  de ses sessions (Cloudflare…) : OpenCode Browse, qui pilote son Brave (outil
  `browse`, ou la commande `browse` : `browse --help`).
- **Recherches et vérifications de l'agent** : navigateur intégré à l'app quand il
  existe ; s'il pose une contrainte, OpenCode Browse.
- Donner l'URL et laisser la page ouverte jusqu'au « go » : l'utilisateur la regarde
  avant de décider. La fermer une fois la PR créée, ou avant de rendre la main s'il n'y
  a pas de PR. Ne fermer que ses propres onglets, jamais ceux de l'utilisateur ; si la
  fermeture est impossible, le dire.

## Tests obligatoires avec chaque correctif ou fonctionnalité

Aucun `fix` ni `feat` ne part en PR sans les tests qui le prouvent, dans la même PR.
Le test d'abord : il échoue sur l'ancien code, il passe avec le changement.

- **Correctif** : un test qui reproduit le bug tel qu'il se produisait.
- **Fonctionnalité** : le comportement nominal, au moins un cas limite (entrée vide,
  valeur inconnue, échec réseau, concurrence…) et le cas où la nouveauté ne doit rien
  changer.
- **Vérifier que le test mord** : casser l'invariant du produit, jamais le harnais, et
  le voir échouer avec un message exploitable.

Changement Rust de fond : suivre le skill
[`verify`](.claude/skills/verify/SKILL.md) (batterie complète et mutation).

### Où vit le test (suivre l'existant, ne pas inventer un harnais)

| Zone | Emplacement et style |
| --- | --- |
| Rust, logique privée | `#[cfg(test)] mod tests` en fin de module |
| Rust, comportement de crate | `crates/<crate>/tests/<sujet>.rs`, nommé par comportement (`invariants.rs`, `properties.rs`) |
| Rust, invariants et bornes | proptest dans `tests/properties.rs`, littéraux frontière épinglés (pas de kill probabiliste) |
| Overlay (JS) | `apps/lc-overlay/dev/tests/<feature>.test.mjs` : `node:test` + `node:assert/strict`, en-tête disant ce que le fichier protège, invariants plutôt que valeurs recopiées |
| Extension | `extension/src/**/<module>.test.ts` à côté du module, vitest (`describe`/`it` en français) |
| Console admin | `apps/lc-admin-web/src/**/<module>.test.ts(x)`, vitest + `@testing-library/preact` |
| App Android, logique pure | `android/core/src/test/kotlin/**/<Sujet>Test.kt`, JUnit 5 + kotest-property, faux serveur `FakeServer` (testFixtures) |
| App Android, composants | `android/app/src/test/kotlin/**/<Sujet>Test.kt`, Robolectric ; bout en bout sur émulateur dans `android/app/src/androidTest` |
| Outils et release | `scripts/release/tests/*.Tests.ps1`, exécutés par `run-tests.ps1` |

### Interdits

- Affaiblir, ignorer ou supprimer un test pour faire passer le code ; un test
  désactivé exige une justification `fichier:ligne` dans la PR.
- Un test qui refait le calcul de l'implémentation ou qui ne peut pas échouer.
- Un test que la CI ne lance pas, sans le dire dans la PR. Jobs : overlay JS =
  `tests JS de l'overlay` (`overlay-tauri.yml`), console admin = `admin-web`
  (`rust.yml`), extension = `extension.yml`, app Android = `android.yml`, captures =
  `régression visuelle` (`visual.yml`).

`## Tests` liste les tests ajoutés (fichier + nom) et les commandes lancées avec leur
résultat. Changement non testable (doc, commentaire) : l'écrire
(`Non applicable : …`).

## Limites connues

- Un défaut réparable qui touche la tâche (test manquant, couverture incomplète, logique
  dupliquée, mesure absente) se corrige dans la même tâche ; il ne se présente pas comme
  une limite acceptée.
- Un défaut indépendant se signale à l'utilisateur, avec sa preuve : c'est lui qui
  décide d'en faire une autre tâche.
- Une limite acceptée est une vraie contrainte (OS, matériel, API externe, choix produit
  explicite), documentée avec sa preuve et son impact.

## Lancer les tests avant de présenter le résultat

Dans l'espace Coder du projet : `projet run "<commande>"`, depuis le dossier de travail.
Sur le PC seulement ce qui dépend de Windows : code `cfg(windows)`, app overlay,
composant micro, installeur, tests PowerShell.

| Zone | Commande |
| --- | --- |
| Rust, ciblé (préféré) | `cargo nextest run -p <crate> --all-features --locked` |
| Rust, format et lint | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` |
| Rust, batterie complète | `cargo xtask verify --offline` (voir [`docs/rust/verification.md`](docs/rust/verification.md)) |
| Overlay (JS) | `node --test apps/lc-overlay/dev/tests/*.test.mjs` |
| Extension | `npm --prefix extension run ci:check` |
| Console admin | `npm test` dans `apps/lc-admin-web` |
| Captures (overlay, console admin) | voir [`tools/visual/README.md`](tools/visual/README.md) ; un changement visuel voulu demande de régénérer les références |
| App Android | `sh android/scripts/coder-gradle.sh verify`, puis `:core:pitest` et, depuis la racine, `python3 android/scripts/pitest-report.py`. Pas d'émulateur dans Coder : les tests `androidTest` tournent dans la CI de la PR ([`docs/android-share.md`](docs/android-share.md)) |

Écrire la sortie complète dans un fichier et lire le vrai code de sortie : un doute se
tranche dans le log, sans relancer une suite longue. Pas deux compilations globales en
même temps.
