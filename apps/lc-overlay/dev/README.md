# `apps/lc-overlay/dev/` — harnais de développement du bridge (hors bundle)

> **AUD-A6-015** : ce dossier n'est **pas** inclus dans `frontendDist` (`web/`).
> Le harnais `bridge-test.html` et ce README servent au développement local et ne
> sont plus embarqués dans l'application ni dans l'installeur release.

Ce dossier contient les outils de développement du bridge Tauri 2 ; les pages
HTML, le CSS et le JS hérités du renderer Electron 2.x sont dans
`apps/lc-overlay/web/` et un fichier **`bridge.js`** y réinstalle l'API publique
`window.livechatOverlay` que ces pages attendent.

L'app Rust Tauri 2 (`apps/lc-overlay/src/`) est complète depuis la Phase 8 : les
pages réelles, les styles et les shims du renderer Electron ont été portés dans
`apps/lc-overlay/web/` (cf. `docs/rust/lc-overlay-shell.md` et
`docs/rust/overlay-bridge.md`). Ce dossier `dev/` ne contient que le harnais de
test manuel et sa documentation.

## Contenu actuel

| Fichier | Rôle |
| --- | --- |
| `bridge.js` | Script classique autonome (aucune dépendance, aucun bundler) qui installe `window.livechatOverlay` (13 méthodes legacy + `authorizedFetch`, soit 14 au total) au-dessus des commandes/événements Tauri 2, avec un mode **mock** si Tauri est absent. |
| `dev/bridge-test.html` / `bridge-test.js` | Harnais navigateur autonome : charge `web/bridge.js`, exerce les 13 méthodes legacy, simule les 3 événements, et affiche le journal des appels. Le script de la page est dans `bridge-test.js` : la CSP de la fenêtre refuse les scripts inline. |
| `board-mock.html` / `board-mock.js` | Harnais de l'application board : simule le shell Tauri (`__TAURI_INTERNALS__`), les guildes, le board, la file, les appairages et les réglages de l'appareil. |
| `serve.mjs` | Serveur statique du harnais : requêtes `Range` (`206`) et pages servies sous la CSP de la fenêtre de l'overlay (voir « Politique de sécurité (CSP) »). |
| `README.md` | Ce document. |

Contenu actuel de `apps/lc-overlay/web/` (embarqué dans le binaire) :

```
web/
├── bridge.js                 <- API window.livechatOverlay (hors de ce dossier dev)
├── overlay.html  overlay.css  overlay.js   <- rendu des médias à l'écran
├── board.html                <- board (guildes, médias, file, admin, appairage)
├── app/                      <- application de la board, modules ES sans build
│   ├── main.js  data.js  app.css
│   ├── core/                 <- ipc, api, état, DOM, notifications
│   ├── views/                <- une vue par fonctionnalité
│   └── styles/               <- une feuille par fonctionnalité
├── renderer-errors.js        <- télémétrie d'erreurs du renderer
├── favicon.ico
├── styles/overlay/*.css
└── dist/renderer/overlay/index.js   <- shim ESM porté
    └── legacy-loader.js + utils (dont twitter-widgets neutralisé)
```

## Intégration dans une page

`bridge.js` doit être chargé comme **script classique**, avant le module de page, de préférence dans le `<head>` :

```html
<script src="./bridge.js"></script>
...
<script type="module" src="../dist/renderer/overlay/index.js"></script>
```

Règles à respecter :

1. **Ne pas** ajouter `type="module"` à `bridge.js` : il doit s'exécuter pendant l'analyse du document, avant les modules
   différés. C'est ce qui garantit que `window.livechatOverlay` existe quand le bootstrap de la page démarre.
2. Ne pas utiliser `defer`/`async` : l'ordre de chargement importe.
3. Le bridge est **idempotent** : si `window.livechatOverlay` existe déjà, il se réinstalle par-dessus (utile en dev avec
   rechargement de HMR, et sans risque en production). Il ne doit y avoir qu'un seul `bridge.js` chargé par page.
4. Aucun `require`, aucun import : le renderer n'a besoin ni de Node ni de bundler, comme aujourd'hui en Electron.

## Modes de fonctionnement

Le bridge choisit son transport au chargement :

| Mode | Détection | Comportement |
| --- | --- | --- |
| `tauri` / transport `internals-invoke` | `window.__TAURI_INTERNALS__?.invoke` présent (toujours le cas en Tauri 2) | Chaque méthode appelle `invoke(commande, { payload })` ou écoute un événement Tauri. |
| `tauri` / transport `global-invoke` | `window.__TAURI_INTERNALS__` absent mais `window.__TAURI__.core.invoke` présent (`app.withGlobalTauri: true`) | Même chose via l'API globale `__TAURI__`. |
| `mock` | Aucun des deux | Aucun réseau, aucun backend : valeurs neutres, événements simulables, journal console. |

L'état est exposé **uniquement en mode mock** (navigateur / ce harnais) ou si la
page pose `window.__LIVECHAT_BRIDGE_DEBUG = true` **avant** de charger
`bridge.js`. En mode Tauri release, ces globals n'existent pas (AUD-A6-010 /
O-007) :

```js
window.__livechatOverlayBridge.mode;          // 'tauri' | 'mock'
window.__livechatOverlayBridge.transport;     // 'internals-invoke' | 'global-invoke' | 'mock'
window.__livechatOverlayBridge.hasNativeEvents; // true si listen/unlisten natifs disponibles
window.__bridgeCalls;                          // journal des appels (max 200)
window.__bridgeLastEvent;                      // dernier événement reçu { event, payload, at }
window.__bridgeMockEmit(event, payload);       // émet un événement vers les listeners locaux
```

### Configuration Tauri actuelle

- `app.withGlobalTauri: false` (P2-E) : le bridge utilise
  `window.__TAURI_INTERNALS__.invoke` + le repli `plugin:event|listen` /
  `transformCallback`. Aucun contenu de page n'a accès à `window.__TAURI__`.
- La permission `core:event:default` (listen/unlisten/emit) est activée par défaut : aucune capability supplémentaire n'est
  nécessaire pour les événements. Les commandes applicatives ne sont pas soumises à l'ACL Tauri.

## Tester dans un navigateur (mode mock)

1. Lancer `node apps/lc-overlay/dev/serve.mjs` puis ouvrir `http://127.0.0.1:8765/dev/bridge-test.html` : la page
   tourne sous la CSP de la fenêtre, comme dans l'app. Ouverte directement (`file://`), elle n'a aucune politique.
2. Vérifier les badges : `mode: mock`, `transport: mock`, `API: 13/13 méthodes` (les 13 méthodes legacy ;
   `authorizedFetch` n'est pas exercée par le harnais car elle nécessite un backend).
3. Exécuter les 10 commandes, s'abonner aux 3 événements, cliquer sur « Simuler `overlay://play|stop|settings` »,
   puis sur **« Tout tester (13 méthodes) »** : le rapport doit afficher `13/13 méthodes exercées — tout est OK`.
4. Le journal du bas montre chaque appel (méthode, statut, argument masqué, résultat, horodatage) ; il se rafraîchit tout
   seul et peut être vidé.

Le harnais n'est pas un runner de tests automatisé : c'est un outil manuel de smoke-test du bridge, utilisable sans
backend ni WebView2. `node --check apps/lc-overlay/web/bridge.js` valide la syntaxe du script.

### Utiliser `__bridgeMockEmit` dans les pages

En mode mock (ou pour tester un listener sans backend), les noms d'événements acceptés sont indifféremment
`play`/`stop`/`settings`/`placement`/`repaint`, `overlay:play`/… ou `overlay://play`/… ; le second argument est le payload
transmis tel quel :

```js
const off = window.livechatOverlay.onPlay((payload) => console.log(payload));
window.__bridgeMockEmit('overlay://play', { jobId: 'demo', durationSec: 5 });
window.__bridgeMockEmit('play', { jobId: 'demo' }); // même effet
off();
```

`__bridgeMockEmit` renvoie le nombre de listeners locaux notifiés (0 si aucun abonnement).

## Harnais board (`board-mock.html`)

`board-mock.html` charge `board-mock.js` puis `web/app/main.js` : l'application
board complète s'affiche dans un navigateur ordinaire, sans serveur ni WebView2.
Le mock ne contacte aucun réseau et ne persiste rien.

Pour lire les vrais médias de `dev/fixtures/`, servir le dossier avec
`node apps/lc-overlay/dev/serve.mjs` puis ouvrir
`http://127.0.0.1:8765/dev/board-mock.html?media`. Ce serveur répond aux
requêtes `Range` (`206`) ; `python -m http.server` ne les gère pas et la barre
de lecture du détail ne peut alors ni avancer ni reculer dans le média.

Options de l'URL :

| Option | Effet |
| --- | --- |
| `?role=admin` (défaut), `?role=member`, `?role=guest` | Rôle et permissions de la guilde active. |
| `?empty` | Démarre sans aucune guilde : la page Paramètres et le rail restent utilisables. |
| `?settings` | `board_take_pending_view` renvoie `settings` une fois au démarrage : la page Paramètres s'ouvre, comme après l'entrée tray « Paramètres… ». |
| `?removed` | Met un retrait de guilde en attente au démarrage. |
| `?media` | Chaque carte sert un média réel distinct de `dev/fixtures/` (vidéo, images JPEG, son avec pochette) et les guildes du rail affichent leurs icônes : vignettes, éditeur de média (frise, découpe, recadrage) et captures du README rendent comme la vraie board. |
| `?covers` | Donne une image de couverture aux vidéos, comme le serveur une fois qu'il en a fait une (vignette de plateforme ou frame de la vidéo) : leurs cartes affichent une image fixe au lieu d'un `<video>` figé sur une frame, et le panneau de détail montre cette image en `poster`. |
| `?nozone` | Aucun écran connu : l'éditeur image n'a pas de zone d'affichage et son aperçu « Taille à l'affichage » retombe sur l'estimation 1920 × 1080. |
| `?latency=1500` | Ajoute 1,5 s à chaque appel `guild_api` (les commandes du shell restent immédiates) : le rail change tout de suite, le board et la file montrent leur squelette. |
| `?update=ready` | L'updater démarre sur `ready` (version 3.2.0 disponible) : Paramètres → Mise à jour affiche le statut et le bouton d'installation. Sans `?autoupdate=off`, la board ne montre pas de bandeau (l'installation est automatique). |
| `?update=downloading` | L'updater démarre sur `downloading` (version 3.2.0) : Paramètres → Mise à jour affiche « Téléchargement de la version 3.2.0… ». |
| `?multitrack` | Ouvre l'éditeur sur trois pistes WAV synthétisées d'un même enregistrement (« Micro », « Discord », « Jeu ») avec `openMontageFromFiles` : pistes nommées à 0 s, envois, aperçu mixé, volume et solo par piste, formes d'onde. `__mock.openMultitrack()` fait la même chose depuis la console. |
| `?autoupdate=off` | Désactive l'installation automatique (`autoUpdate: false`) : avec `?update=downloading` ou `?update=ready`, la board affiche le bandeau de mise à jour. Dans le navigateur, l'installation échoue (pas d'installeur) et l'erreur reste dans le bandeau. |
| `?readonly` | Session en lecture seule (invitation) d'un membre : l'onglet Soundboard se lit et joue ses sons, ses écritures répondent `403 read_only_session`. Avec `?role=guest`, l'onglet explique qu'il est réservé aux membres (`403 member_required`). |
| `?soundboard=empty` | Aucun média du board de « Les Sardines » n'a de son : la soundboard est vide (état d'accueil de l'onglet). |
| `?importing`, `?importing=40` | La première carte (« Chat qui tombe ») est un média encore en import, comme l'ingestion progressive du serveur : `processing: true`, route du média en 404. Il devient prêt après 15 s (ou le nombre de secondes donné), avec le `board-changed` `updated` du serveur ; l'éditeur ouvert pendant l'attente se charge alors tout seul. |
| `?longmedia=<url>`, `?longsound=<url>`, `?longduration=<s>` | La première carte vidéo (« Chat qui tombe ») et la première carte son (« Vine boom ») lisent un long média servi à côté (par exemple un enregistrement de 65 min fait avec ffmpeg, jamais commité), d'une durée de `<s>` secondes : ouverture de l'éditeur en streaming, média de plus d'une heure. Le serveur à côté doit répondre aux requêtes `Range` et envoyer les en-têtes CORS. |
| `?longexpiry=<s>` | Avec `?longmedia`/`?longsound` : leur adresse porte un `exp` à `<s>` secondes, signé de nouveau à chaque lecture de l'item, comme les adresses du serveur. Un serveur à côté qui refuse un `exp` passé montre comment l'éditeur relit le média depuis une adresse fraîche. |

Depuis la console :

| Appel | Effet |
| --- | --- |
| `__mock.openSettings()` | Émet `overlay://navigate` `{ view: 'settings' }`, l'équivalent de l'entrée tray. |
| `__mock.settings` | Objet `SettingsView` simulé (affichage, volumes, raccourcis, disposition, profil). |
| `__mock.emit(event, payload)` | Émet un événement vers les listeners du board (par exemple `overlay://device-settings` avec une copie). |
| `__mock.finishPlaying()` | Termine le média à l'antenne et passe au suivant. |
| `__mock.finishImport()`, `__mock.failImport()` | Avec `?importing` : termine l'import tout de suite, ou le fait échouer (la carte quitte le board, `board-changed` `deleted`). `__mock.failImport({ keep: true })` : échec du nouveau média d'une carte remplacée, la carte reste avec `failed: true` (`board-changed` `updated`). |
| `__mock.finishPlacement(zone)` | Fait ce que fait l'overlay en fin de placement : enregistre `zone` (`{ x, y, width, height }`) ou annule (`null`), puis émet `overlay://device-settings`. |
| `__mock.reconnect(guildId)`, `__mock.restartServer()`, `__mock.removeGuild(guildId, reason)` | Simulent les incidents de connexion et les retraits de guilde. |
| `__mock.soundboard.cache(itemId, état)` | Passe un son de la soundboard à `ready`, `pending` ou `failed` et émet `overlay://soundboard-cache`. |
| `__mock.soundboard.refuse(raccourci)` | Windows refuse ce raccourci : `overlay://shortcut-conflicts` le signale (`os_refused`). |
| `__mock.soundboard.mode('overlap')` | Les sons de la soundboard se superposent au lieu de se couper. |
| `__mock.soundboard.changed()` | Simule une modification depuis un autre appareil du membre (`overlay://soundboard-changed`). |
| `?mic=…`, `__mock.mic` | État des micros de la soundboard : `missing` (build sans assistant), `installed` (composant sur le MV7), `unplugged` (sur un micro débranché), `off` (sur un micro désactivé dans Windows), `repair` (retiré par Windows), `disabled` (composant désactivé), `orphan` (reste d'installation). Modifier `__mock.mic` puis `__mock.emit('overlay://mic-devices-changed')` simule un changement signalé par Windows : l'onglet Soundboard affiché relit l'état. |

Commandes shell simulées pour les réglages :

- `settings_get` renvoie une copie profonde du `SettingsView` ; `settings_set`
  valide aussi le booléen `autoUpdate` (installation automatique des mises à
  jour) ;
  valide les champs du contrat (`selectedDisplayKey`, `volume`,
  `guildVolumes`, `generalMute`, `showText`, `autoStart`, `shortcuts`,
  `layout`, `profile`) et répond `{ ok: false, field, message, settings }` sur
  une valeur invalide — un raccourci contenant « Bad » est refusé. Les volumes
  sont ramenés dans leur plage, la zone d'affichage est normalisée et `null`
  réinitialise un objet, comme dans le shell.
- Chaque modification réussie émet `overlay://device-settings` avec une copie
  profonde.
- `settings_identify_displays` renvoie `{ count: 2 }` ;
  `settings_test_media` renvoie `{ ok: false, reason: "overlay_busy" }` tant
  qu'un média passe, `{ ok: true }` sinon ; `settings_preview_layout` garde
  chaque brouillon de mise en page dans `__mock.previewLayouts` ;
  `settings_placement_start` passe `placing` à `true` et
  `settings_placement_cancel` l'annule ; `overlay_check_updates` simule une
  version 3.2.0 trouvée puis téléchargée (`settings.update` passe à `ready`) et
  `overlay_install_update` échoue (pas d'installeur dans un navigateur).
- Les items du board portent `mediaUrl` (data URI SVG) et
  `mediaUrlExpiresAt` (une heure après le chargement), comme le serveur signé.
- `pairing_consume` répond `display_name_required` pour le code `NOPSEUDO`
  sans pseudo, et `pairing_code_invalid_or_expired` sinon.
- `PATCH /overlay/profile` mémorise le pseudo et l'avatar de la guilde (avatar
  `null` pour le retirer, clé absente pour conserver la valeur).

Soundboard (onglet Soundboard) :

- `/overlay/soundboard/*` suit le §7.7 de `docs/rust/server-overlay.md` : lecture,
  `PUT entries/{itemId}` (tous les réglages, absent = défaut), catégories,
  `PUT order`, en mémoire par guilde. La soundboard est implicite : tout média
  sonore du board y est (une image, une vidéo muette — « Sans titre » — et les
  lives en sont exclus), les nouveaux arrivent à la suite, sans catégorie ; il
  n'y a ni ajout ni retrait. Les refus du serveur sont simulés :
  `member_required` pour un invité, `read_only_session` avec `?readonly`,
  `not_audible` pour une image, une vidéo muette ou un live, `accelerator_taken`,
  `category_name_taken`, `order_mismatch`. Chaque écriture émet ensuite
  `overlay://soundboard-changed`, `overlay://shortcut-conflicts` et
  `overlay://soundboard-cache`, comme le shell après sa synchro.
- Moteur : `soundboard_play` (erreurs `not_cached` et `unknown_item`),
  `soundboard_stop`, `soundboard_pause_toggle`, `soundboard_replay`,
  `soundboard_next`, `soundboard_previous`, `soundboard_random` (comme le
  shell : `unknown_item` sans son où piocher, `not_cached` quand aucun n'est
  prêt : en préparation sur le serveur ou indisponible) ; la lecture émet `overlay://soundboard-playback` dix fois par seconde. « Sad violin » est
  en préparation sur le serveur, « Ah shit, here we go again » en échec.
- Vu-mètre et aperçu : `soundboard_meter_start` / `_stop` et
  `soundboard_levels_get` (bail de 2 s renouvelé par chaque lecture des
  niveaux, comme le shell) ; `soundboard_preview` (mêmes erreurs que
  `soundboard_play`) n'apparaît pas dans la lecture du board mais compte dans
  le niveau des sons ; `soundboard_stop` l'arrête.
- Raccourcis : `soundboard_check_accelerator` compare aux raccourcis de
  l'appareil, aux raccourcis de média du board et à la soundboard ;
  `shortcut_conflicts_get` signale le raccourci de « Fanfare… », pris par le
  raccourci de board de « Chat qui tombe ».

### Politique de sécurité (CSP)

`serve.mjs` envoie chaque page HTML avec l'en-tête `Content-Security-Policy` de
la vraie fenêtre : la chaîne `app.security.csp` de
`apps/lc-overlay/tauri.conf.json`, lue à chaque chargement de page (jamais une
copie). Ce que la fenêtre de l'app bloque est donc bloqué aussi dans le
harnais, avec la même violation dans la console du navigateur.

- Une violation CSP dans la console du harnais est un bug de l'app : corriger
  la fonctionnalité, ou la politique dans `tauri.conf.json` **et**
  `tauri.beta.conf.json`, jamais le harnais. Exemple : en 3.36.1, l'aperçu
  mixé de l'éditeur lit les fichiers locaux et les pistes d'un replay par
  `fetch(blob:…)`, que `connect-src` sans `blob:` refuse ; `?multitrack` et un
  replay (`?recorder`, `__mock.pressSaveReplay()`) le montrent désormais.
- La politique modifiée s'applique au rechargement suivant de la page, sans
  relancer le serveur.
- Scripts, feuilles de style et médias sont servis sans en-tête : la politique
  d'un document est celle de sa page.
- Si `tauri.conf.json` n'a pas de `app.security.csp` lisible (fichier absent,
  JSON invalide, chaîne vide ou objet), la page répond `500` avec la cause
  plutôt que de partir sans politique.
- Aucune page du harnais n'est exemptée : elles ne contiennent ni `<script>`
  inline ni attribut `on…=` (refusés par `script-src 'self'`), et chaque
  script qu'elles chargent existe. `dev/tests/dev-server.test.mjs` le vérifie
  pour chaque `dev/*.html`.
- Écarts qui restent : l'origine est `http://127.0.0.1:8765`, pas
  `http://tauri.localhost` (`'self'` et les URL `blob:` suivent l'origine) ;
  Tauri complète la politique pour ses propres scripts injectés (nonces),
  absents du harnais ; une page ouverte en `file://` n'a aucune politique.

## Mode mock en détail

| Méthode | Valeur simulée |
| --- | --- |
| `getConfig()` | `{ serverUrl: null, clientToken: null, guildId: null, clientId: null, guestMode: false, showText: true, volume: 1, mediaBindings: {} }` |
| `rendererReady()` | No-op ; planifie l'émission `overlay://settings` (comme le fait le main après le handshake). |
| `reportError` / `reportPlaybackState` / `reportPlaybackStop` | No-op, journalisés dans le journal des appels. |
| `consumePairing()` | `{ ok: true }` — **aucune requête réseau** n'est faite. |
| `getMediaBindings()` | `{ bindings: {} }` |
| `setMediaBindings(payload)` | `{ ok: true, bindings: <payload normalisé>, failedAccelerators: [] }` |
| `triggerMedia()` / `stopMediaPlayback()` | `{ ok: true }` |

Rien n'est persisté : le mock ne lit ni n'écrit de configuration, ne contacte pas le serveur et ne crée pas de fenêtre.

## API exposée (contrat inchangé)

Les 13 méthodes legacy, signatures et payloads sont identiques à `overlay/src/preload/index.ts` ; seul le transport change.
Depuis P1-11, une 14<sup>e</sup> méthode additive, `authorizedFetch(url, options)`, est exposée pour l'authentification
Bearer du board (voir `docs/rust/overlay-bridge.md` §12.4). Le placement de la zone d'affichage ajoute
`onPlacement(cb)` et `finishPlacement(p)` (§14.6), et la mémoire du board libéré `onRepaint(cb)`. Tableau complet, canaux, handlers et sémantique :
**`docs/rust/overlay-bridge.md`**.

| Méthode | Forme |
| --- | --- |
| `getConfig()` | `Promise<OverlayConfig>` |
| `rendererReady()` | fire-and-forget |
| `onPlay(cb)` / `onStop(cb)` / `onSettings(cb)` | retourne une fonction de désabonnement |
| `reportError(p)` / `reportPlaybackState(p)` / `reportPlaybackStop(p)` | fire-and-forget |
| `consumePairing(p)` | `Promise<{ ok: boolean }>` |
| `getMediaBindings()` / `setMediaBindings(p)` | `Promise<…>` |
| `triggerMedia(p)` / `stopMediaPlayback()` | `Promise<{ ok, reason? }>` |
| `onPlacement(cb)` | retourne une fonction de désabonnement ; payload `{ active, layout? }` |
| `finishPlacement({ zone })` | `Promise<null>` ; en mock, émet `overlay://placement` `{ active: false }` |
| `onRepaint(cb)` | retourne une fonction de désabonnement ; sans payload, l'overlay dessine quelques images (board détruit) |

Les méthodes fire-and-forget renvoient une `Promise` **toujours résolue** (échec journalisé en `console.warn`) afin de ne
jamais produire de rejet non géré dans le renderer legacy, qui ignore leur retour. Les méthodes de type `invoke`
propagent l'erreur normalisée en `Error` (avec `.message` exploité par les pages, ex. appairage).

## Sécurité et hygiène

- Le journal des appels (`window.__bridgeCalls`) masque récursivement les clés sensibles (`token`, `code`, `sig`,
  `secret`, `password`, insensible à la casse) et tronque les chaînes de plus de 300 caractères.
- Le mode mock ne doit jamais être considéré comme une validation d'intégration : il ne teste pas les commandes Rust.
- Aucun secret n'est inclus dans ce dossier ni dans le harnais ; les payloads d'exemple sont fictifs.

## Limites connues

- Le harnais est un outil manuel de smoke-test : il n'exerce pas le backend Rust (commandes, WebSocket, appairage) et ne
  remplace pas les tests `cargo test -p lc-overlay`.
- `authorizedFetch` et les appels réseau du board ne sont pas testables en mode mock (pas de backend) : utiliser l'app
  réelle avec un serveur local pour ces parcours.
- Les diagnostics du bridge (`__bridgeCalls`, `__bridgeMockEmit`, etc.) ne sont
  exposés qu'en mode mock ou via `window.__LIVECHAT_BRIDGE_DEBUG = true` posé
  avant `bridge.js` : un installeur release n'expose rien (P2-E / O-007).
- `bridge-test.html` n'est pas exécuté en CI : les tests Rust couvrent la matrice IPC et le bridge est vérifié par
  `node --check`. La CI vérifie seulement que les pages du harnais peuvent vivre sous la CSP de la fenêtre
  (`dev/tests/dev-server.test.mjs`, job `tests JS de l'overlay`).

## Vérifications

```powershell
node --check apps/lc-overlay/web/bridge.js
```

```powershell
node --test apps/lc-overlay/dev/tests/dev-server.test.mjs
```

Le harnais se vérifie à l'œil dans un navigateur, ou via le bouton « Tout tester (13 méthodes) » (méthodes legacy).
