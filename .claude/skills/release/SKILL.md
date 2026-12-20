---
name: release
description: Use when the user asks to release, ship or publish a new version of the LiveChat server, overlay, extension or Android app ("fais une release", "sors le serveur", "nouvelle version de l'overlay"). Picks the version numbers, prepares the release PR, then tags, builds, deploys to the host and publishes after one "go".
---

# Release LiveChat (serveur, overlay, extension, app Android)

Claude sort les versions ; l'utilisateur ne donne qu'**un seul feu vert**. Conception :
`docs/superpowers/specs/2026-11-17-release-automation-design.md`.

Outil : `scripts/release.ps1` (Windows PowerShell 5.1 ou pwsh 7), depuis la racine
du dépôt :

```powershell
powershell -NoProfile -File scripts/release.ps1 plan            # changements depuis le dernier tag
powershell -NoProfile -File scripts/release.ps1 bump overlay 3.6.0
powershell -NoProfile -File scripts/release.ps1 check           # une seule version par composant
powershell -NoProfile -File scripts/release.ps1 deploy-server 3.6.0
```

## 0. Configuration du déploiement

Le dépôt est public : l'hôte SSH et l'URL publique ne sont **pas** versionnés (les
valeurs du code sont des placeholders `192.0.2.59` / `livechat.example.com`).
`deploy-server` les lit dans l'environnement et refuse de tourner s'ils manquent :

| Variable | Rôle |
| --- | --- |
| `LIVECHAT_SSH_HOST` | hôte SSH du serveur, ex. `root@server.lan` (requis) |
| `LIVECHAT_PUBLIC_URL` | URL publique vérifiée après déploiement, ex. `https://livechat.example.com` (requis) |
| `LIVECHAT_SSH_EXE` | chemin de `ssh.exe` (facultatif) |
| `LIVECHAT_IMAGE_NAME` | image serveur (facultatif, pour un fork) |

Les définir une fois dans un fichier `.env` à la racine du dépôt (ignoré par
git, jamais versionné, voir `.env.example`) :

```
LIVECHAT_SSH_HOST=root@server.lan
LIVECHAT_PUBLIC_URL=https://livechat.example.com
```

`scripts/release.ps1` charge ce fichier au démarrage (`Import-DotEnv`) : les
commandes `plan`, `check` et `deploy-server` fonctionnent ensuite sans rien
exporter. Une variable déjà présente dans l'environnement garde la priorité,
pour une surcharge ponctuelle :

```powershell
$env:LIVECHAT_SSH_HOST = 'root@server.lan'
$env:LIVECHAT_PUBLIC_URL = 'https://livechat.example.com'
powershell -NoProfile -File scripts/release.ps1 deploy-server 3.6.0
```

### Chemins de l'hôte (variables GitHub)

Où l'hôte range les fichiers du serveur n'est pas versionné non plus. Quatre
chemins, tous requis par `deploy-server` :

| Variable | Rôle |
| --- | --- |
| `LIVECHAT_HOST_TEMPLATE` | fichier qui décrit le conteneur, avec son image dans `<Repository>` |
| `LIVECHAT_HOST_DATA` | dossier de la base de données |
| `LIVECHAT_HOST_BACKUPS` | dossier qui reçoit une sauvegarde par déploiement |
| `LIVECHAT_HOST_UPDATE` | commande qui recrée un conteneur depuis son fichier |

Ils sont rangés dans les **variables GitHub du dépôt** (Settings → Secrets and
variables → Actions → Variables), que seuls ses collaborateurs peuvent lire.
`deploy-server` lit avec `gh variable get` ceux que l'environnement n'a pas ;
une valeur de `.env` ou du shell garde la priorité. Les créer ou les changer :

```powershell
gh variable set LIVECHAT_HOST_DATA --body "<chemin>"
```

Un chemin manquant, ou qui n'est pas un chemin absolu simple (lettres,
chiffres, `.`, `_`, `-`, `/`), arrête le déploiement avant tout contact avec
l'hôte : ces valeurs sont écrites dans un script lancé en root. Ce ne sont pas
des secrets GitHub : un secret ne peut être relu que par un workflow, pas par
`deploy-server` qui tourne sur le PC. Ne jamais les écrire dans un fichier
versionné, une PR ou des notes de version, ni les afficher dans un log de CI.

Ne jamais committer ces valeurs ni les afficher (hôte = information
d'infrastructure, et le template du conteneur contient des secrets).

## Pièges d'invocation (Windows)

- **Suite complète du workspace** : un seul passage, sortie redirigée, puis le
  vrai code de sortie.

  ```powershell
  cmd /c "cargo test --workspace --offline > .tmp\workspace-test.log 2>&1"
  "exit=$LASTEXITCODE"
  ```

  Un code de sortie douteux se tranche dans le log (chercher `test result:
  FAILED`, `failures:`). Relancer une suite déjà verte « pour vérifier » coûte
  plusieurs minutes et jette la seule preuve disponible ; c'est arrivé une fois
  sur une release et a coûté ~4 min sur le chemin critique.
- **`deploy-server` sous `cmd.exe`** : `*>` est une redirection PowerShell, pas
  une syntaxe cmd. `powershell -NoProfile -File scripts\release.ps1 deploy-server
  3.19.2 *> deploy.log` fait arriver `*>`, `deploy.log`, `2>&1` comme arguments
  positionnels ; le script refuse quand la liste d'arguments est inattendue et
  nomme ce qu'il a reçu. Utiliser `> deploy.log 2>&1`.

## 1. Plan

1. `git fetch --tags origin`, puis `release.ps1 plan` sur `origin/main` à jour
   (dans un worktree propre sur `origin/main` si l'arbre courant est sur une autre
   branche ou a des modifications).
2. Vérifier que l'image de `main` se construit : le job `image (build + smoke)`
   ne tourne pas sur les PR, c'est donc le run de `main` qui prouve que l'image
   de la prochaine release se construit.

   ```powershell
   gh run list --workflow rust.yml --branch main --limit 1
   gh run view <id>        # « image (build + smoke) » doit être ✓ dans la liste des jobs
   ```

   Rouge, en cours, ou run sans ce job : **ne pas proposer de version** ; d'abord
   corriger (ou attendre un run vert) sur `main`. Un job `skipped` ne prouve rien :
   il n'est sauté que sur les PR.
3. Lire les commits listés pour chaque composant, et les diffs quand le titre ne
   suffit pas à classer le changement. Ignorer un commit qui ne fait que changer
   la version d'un autre composant.
4. Composant sans commit depuis son dernier tag : pas de release.

## 2. Choisir le numéro

Par composant, sur ses propres changements depuis son dernier tag ; le niveau le
plus haut l'emporte :

- **patch** : uniquement des corrections ou du réusinage, rien de nouveau visible
  par l'utilisateur, aucune migration de base.
- **minor** : nouvelle fonction, commande Discord, réglage, route API, migration de
  base additive, ou changement visible de l'interface.
- **major** : casse les clients installés (relèvement de `DEFAULT_MIN_OVERLAY_VERSION`
  dans `crates/lc-protocol/src/lib.rs`, protocole incompatible), retrait d'une
  fonction utilisée, ou refonte.
- Extension : reste en 0.x (première release : 0.2.0) ; en 0.x un changement
  cassant donne un minor.
- App Android (`android`) : reste en 0.x (première release : 0.1.0) ; mineur et
  correctif restent sous 100 (le `versionCode` Android en est calculé).
- `plan` signale « shared crates changed since the last server release » : les
  crates `lc-protocol` / `lc-domain` ont changé, proposer **aussi** une release
  serveur.
- Release cassante : la version minimale est relevée dans le code (livrée avec
  l'image), et la proposition annonce la coupure de quelques minutes pour les
  anciens overlays (entre le déploiement du serveur et la publication de l'overlay).

## 3. Proposer et attendre le « go »

Message à l'utilisateur, une ligne par composant :

```
serveur   3.5.1 → 3.6.0 (minor) — bannissement de membres, envoi en morceaux
overlay   3.5.0 → 3.6.0 (minor) — vitesse d'édition, vignettes, sélection multiple
extension 0.1.0 → 0.2.0 (minor) — durée d'affichage des images
```

puis le résumé des changements. **Attendre « go »** (ou un numéro corrigé). Ce
« go » vaut accord pour committer, pousser, merger, taguer, publier et déployer
**cette** release, et rien d'autre.

## 4. Préparer la PR de release

1. Branche `release/<résumé>` (ex. `release/server-3.6.0-overlay-3.6.0`) depuis
   `origin/main`, dans un worktree si l'arbre courant a des modifications (jamais de
   lien vers `node_modules` du dépôt principal).
2. `release.ps1 bump <composant> <version>` pour chaque composant, puis `check`.
   Un bump serveur réécrit aussi `fuzz/Cargo.lock` : `fuzz/` est un workspace à
   part qui répète la version des crates serveur qu'il lie, et
   `verification-nightly` le teste en `--locked`. Committer ce fichier avec le
   bump, sinon la nightly casse (le `check` de la PR le signale).
3. Tests : `cargo test --workspace --offline` si serveur ou overlay ; dans
   `extension/`, `npm ci` puis `npm run ci:check` si extension ; `./gradlew verify`
   dans `android/` si app Android (dans Coder).
4. Commit `Release server 3.6.0 and overlay 3.6.0` (anglais, impératif, sans
   `Co-Authored-By`), push, PR vers `main` avec les notes de version (par
   composant : numéro, niveau, raison, changements), sans mention de Claude.
5. Attendre la CI de la PR (`gh pr checks <n> --watch`). Rouge : corriger sur la
   branche de release. Vert : `gh pr merge <n> --merge` (sans `--delete-branch` :
   lancé depuis un worktree, il tente de basculer sur `main` et peut renvoyer une
   erreur alors que le merge a réussi ; vérifier avec `gh pr view <n> --json state`).
   Le dépôt a « Automatically delete head branches » activé
   (`delete_branch_on_merge: true`) : GitHub supprime la branche distante au
   merge, rien à pousser. Retirer ensuite le worktree.

## 5. Tags et builds (GitHub)

Au merge, `release.yml` pose les tags `<composant>-vX.Y.Z` sur le commit de merge
et lance `server-image.yml`, `overlay-tauri.yml`, `extension.yml`, `android.yml` sur
ces tags.
Suivre : `gh run list --workflow release.yml -L 1`, puis vérifier dans son log
(`gh run view <id> --log`) une ligne `<tag> pushed, build started` par composant :
un run vert qui dit « not a release merge » ou « nothing tagged » n'a rien fait.
Alors relancer le job (`gh run rerun <id>`) ; il pose les tags manquants et relance
les builds des tags déjà posés sur ce commit (même reprise si un lancement de build
a échoué). Ensuite `gh run list --workflow <build>.yml -L 3` et
`gh run watch <id> --exit-status`.
Un build rouge : **ni déploiement ni publication**, prévenir l'utilisateur avec
l'erreur.

## 6. Finir (dans cet ordre)

1. **Serveur** (si publié) : définir `LIVECHAT_SSH_HOST` et `LIVECHAT_PUBLIC_URL`
   dans l'environnement (section 0), puis `release.ps1 deploy-server X.Y.Z`. Le script
   télécharge l'image, arrête proprement le conteneur, sauvegarde la base et le
   template dans `$LIVECHAT_HOST_BACKUPS/before-X.Y.Z-<date>/` (vérifiés
   avec `cmp`), change l'image du template, lance `$LIVECHAT_HOST_UPDATE` puis
   `docker start`, attend que `/health` annonce X.Y.Z avec db et discord `ok`,
   vérifie « Discord prêt » dans les logs et le 403 de `/admin/` depuis une adresse
   non autorisée. **Une fois ces vérifications passées seulement**, il supprime
   l'image précédente de l'hôte (`docker image rm`), pour qu'un déploiement
   n'empile pas une image par version : le disque de l'hôte se remplit sinon à
   chaque release. Une image déjà absente ou encore référencée est signalée sans
   faire échouer un déploiement vérifié ; une image d'un autre dépôt (fork, build
   local) est laissée en place, elle n'est pas forcément re-téléchargeable. La
   commande `ROLLBACK` ci-dessous s'exécute avant cette suppression (l'image est
   encore locale) ; revenir à l'ancienne version **après** un déploiement réussi
   repasse par un `docker pull` de son tag. En cas
   d'échec pendant le script hôte, il remet le template
   sauvegardé, recrée et relance le conteneur ; en cas d'échec des vérifications
   (nouvelle image en mauvaise santé), il affiche l'image précédente, le dossier de
   sauvegarde et la commande `ROLLBACK` (template + base) à lancer sur l'hôte. La
   rapporter telle quelle à l'utilisateur, ne pas la lancer sans son accord (elle
   remet une base plus ancienne), et **ne pas publier l'overlay**.
2. **Notes de version** (overlay, extension et app Android publiés) : la CI ne met qu'un texte
   fixe (installation). Ajouter **devant**, en français, un bloc
   `Changements depuis <version précédente> :` puis des sections (`Board`,
   `Overlay`, `Serveur` pour l'overlay ; `Extension`, et `Serveur` si utile, pour
   l'extension), une ligne par changement visible, rédigée pour l'utilisateur à
   partir des commits et diffs lus à l'étape 1 (pas les titres de commit
   anglais). Pour l'overlay, finir par la compatibilité (« Les overlays X.Y.Z
   continuent de fonctionner avec un serveur A.B.C. » ou la coupure annoncée).
   Écrire le corps complet (bloc + texte fixe existant) dans un fichier, puis
   `gh release edit <tag> --notes-file <fichier>`. Modèle : `overlay-v3.5.0`.
3. **Overlay** (si publié), seulement après un serveur vérifié (ou sans release
   serveur : vérifier `https://livechat.example.com/health`) :
   `gh release edit overlay-vX.Y.Z --draft=false --latest`. C'est ce qui déclenche
   la mise à jour de tous les overlays installés.
4. **Extension** : la release GitHub avec le zip est créée par la CI (notes
   ajoutées au point 2) ; le même run envoie le zip au Chrome Web Store et
   soumet la version à la relecture (job `publish-webstore`). Vérifier dans le log
   `submission: PENDING_REVIEW` ; l'approbation peut prendre quelques heures et
   c'est elle qui met à jour les extensions installées. L'API ne touche pas la
   fiche (logo, captures, description) : rappeler à l'utilisateur ce qui reste à
   modifier dans la console, textes prêts dans `docs/store/`. Ne jamais la marquer
   *Latest*.
5. **App Android** : le run `android.yml` du tag signe l'APK et crée la release
   `android-vX.Y.Z`, puis met à jour la release glissante `android-latest`
   (`livechat-android.apk` du QR code de la board, `version.json` lu par les apps
   installées : c'est ce qui leur annonce la mise à jour). Vérifier dans le log la
   ligne `Signed … with certificate …`, puis que
   `gh release view android-latest --json assets` liste les deux fichiers. Ajouter
   les notes comme au point 2 (section `App Android`). Première release : la clé de
   signature doit exister (`android/scripts/new-signing-key.ps1`, lancé par
   l'utilisateur, voir `docs/android-share.md`) ; sans elle le run échoue en
   nommant le secret manquant. Ne jamais la marquer *Latest*.
6. Compte rendu : versions sorties, liens des releases, image déployée, dossier de
   sauvegarde, ce qui n'a pas pu être vérifié.

## Canary (optionnel)

**Mise en place unique** (une seule fois, jamais répétée) :

1. Créer un **bot de TEST** dans le portail développeur Discord (jamais le bot de production) et noter son `DISCORD_CLIENT_ID`.
2. Inviter ce bot de test dans un **guild de TEST**.
3. Sur l'hôte, créer **une seule fois** le fichier `$LIVECHAT_HOST_DATA-canary.env` (en root, `chmod 600`) contenant le `DISCORD_TOKEN` et le `DISCORD_CLIENT_ID` du bot de test, plus un `ADMIN_UI_TOKEN` et un `MEDIA_URL_SECRET` réservés au canary. **Ce skill n'affiche ni ne crée jamais ce fichier** : il est créé manuellement, une seule fois, par l'utilisateur sur l'hôte.
4. Vérifier que le port 3001 est libre sur l'hôte : `ss -ltn | grep ':3001 '`.

**Utilisation** :

```powershell
powershell -NoProfile -File scripts/release.ps1 deploy-server X.Y.Z -Canary
```

**Ce que ça prouve** : la nouvelle image démarre en conteneur `LiveChat-canary` (port `127.0.0.1:3001`) sur une **copie** des vraies données (sqlite sauvegardées), avec le fichier d'env du bot de test. Le script vérifie que le serveur démarre, que `/health` répond (nouvelle version + db ok + discord ok) et que le bot se connecte à Discord — **avant** de toucher au conteneur principal. En cas de succès, le canary est supprimé et le déploiement principal continue.

**Coût** : environ 90 s de downtime supplémentaire au maximum en pratique (le conteneur principal est déjà arrêté pendant la vérification) ; le pire cas théorique est ~315 s (45 sondes × (5 s de timeout curl + 2 s de sommeil)).

**En cas d'échec du script** : le script affiche `CANARY FAILED`, supprime le conteneur canary et redémarre le conteneur principal **sur l'ancienne image** (template non modifié) — le déploiement est abandonné avant tout changement au template. Cette garantie vaut pour toute erreur **du script** ; une interruption brutale n'y est pas soumise (voir ci-dessous).

**Fenêtre d'interruption (résiduelle)** : le script ne piège que les erreurs (`ERR`), pas les signaux (`INT`/`TERM`/`HUP`). Une interruption brutale de l'opérateur (SSH coupé, Ctrl-C, reboot de l'hôte) pendant la fenêtre canary — jusqu'à ~315 s de sondes au pire — peut donc laisser le conteneur principal arrêté et le canary vivant, sans nettoyage ni restauration automatiques. Cette exposition préexistait au canary (chaque déploiement s'écoule entre `docker stop LiveChat` et `docker start LiveChat`, ~20 s) ; le canary ne fait que l'élargir. Reprise manuelle : `docker rm -f LiveChat-canary` (échoue sans conséquence si le conteneur n'existe plus), puis `docker start LiveChat` ; si le `sed` du template avait déjà eu lieu, rétablir d'abord l'image précédente (rappelée par la valeur `PREV_IMAGE` du message de rollback) avant de relancer le conteneur.

## Sauvegardes et supervision (mise en place unique)

Fonctionnement et restauration : `docs/rust/packaging.md` §7.3. Les secrets (config
rclone, webhook Discord, URL publique) sont créés **une seule fois, par
l'utilisateur** ; ce skill ne les crée, ne les lit ni ne les affiche jamais.

1. **Alertes** (avant la release, rien ne dépend du serveur) : créer un webhook
   dans un salon Discord privé, puis le secret GitHub `DISCORD_ALERT_WEBHOOK` (URL
   du webhook, pour les nightlies ; Settings → Secrets and variables → Actions →
   Secrets). Déployer ensuite le Worker Cloudflare de `deploy/uptime`, qui sonde
   `/health`, avec ses deux secrets `DISCORD_ALERT_WEBHOOK` et `LIVECHAT_HEALTH_URL`
   (commandes : `docs/rust/packaging.md` §7.3). `wrangler tail livechat-uptime` doit
   montrer `state: ok` en moins de 10 minutes.
2. **Instantanés** (après la release du serveur qui contient `BACKUP_DIR`) : ajouter
   au template du conteneur `BACKUP_DIR=/app/data/backups`, puis recréer le
   conteneur. `/health` doit répondre `backup:"ok"` peu après le démarrage.
3. **Copie dans le cloud** : sur l'hôte, créer le remote rclone (stockage au
   choix) dans un fichier `rclone.conf` hors du dossier de données, `chmod 600`.
   Dans `.env` du PC (jamais versionné) :

   | Variable | Rôle |
   | --- | --- |
   | `LIVECHAT_HOST_RCLONE_CONFIG` | chemin de ce `rclone.conf` sur l'hôte |
   | `LIVECHAT_RCLONE_REMOTE` | nom du remote dans ce fichier (lettres, chiffres, `_`, `-`) |

   Puis :

   ```powershell
   powershell -NoProfile -File scripts/release.ps1 install-backup
   ```

   Le script copie `deploy/backup/offsite.sh` dans `$LIVECHAT_HOST_BACKUPS`, lance
   un premier envoi avec essai de restauration (`OFFSITE INSTALLED` attendu) et
   affiche la ligne à planifier sur l'hôte **toutes les 6 h** (planificateur de
   l'hôte, ajouté par l'utilisateur).
4. **Exiger la copie** : une fois la planification en place, ajouter au template
   `BACKUP_OFFSITE_MAX_AGE_HOURS=24` et recréer le conteneur. Une copie qui échoue
   un jour entier passe alors `/health` en `backup:"stale"`, et la sonde prévient.

Relancer `install-backup` après un changement de `deploy/backup/offsite.sh`.

## Interdits

- Rien ne part sans le « go » de l'utilisateur pour cette release.
- Jamais d'overlay *Latest* avant la vérification du serveur.
- Jamais de bêta, d'extension ni d'app Android marquée *Latest*.
- Jamais afficher les variables d'environnement du conteneur (secrets).
