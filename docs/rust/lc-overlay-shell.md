# Coquille Tauri 2 — `apps/lc-overlay` (Phase 8a)

Document de conception et de passation de la Phase 8a : coquille applicative
Tauri 2 de l'overlay LiveChat, **sans** client WebSocket ni renderer définitif.
Le contrat exposé au renderer (`window.livechatOverlay`, 13 méthodes) et les
décisions de fenêtres/config sont ceux de [`overlay-bridge.md`](overlay-bridge.md)
et du [`poc-tauri-report.md`](poc-tauri-report.md).

Statut : shell compilé, testé et vérifié le 2026-11-10 (Windows 11, rustc/cargo
1.99.1, tauri 2.12.5, tauri-cli 2.12.4). Aucun commit effectué.

## 1. Périmètre

| Inclus en 8a | Réservé à 8b |
| --- | --- |
| Projet Tauri 2 complet (`cargo`, `build.rs`, `tauri.conf.json`, `tauri.beta.conf.json`) | Client WebSocket `tokio-tungstenite 0.29` + protocole v2 |
| Config legacy 16 champs, chemin forcé `%APPDATA%\LiveChat\config.json`, `.bak`, migration | Appairage HTTP réel (`pairing_consume`) |
| 2 fenêtres (overlay/board), click-through, topmost 2 s, styles Win32 | Renderer définitif (copie `overlay/renderer/**`, overlay.html/board.html) |
| Tray compact (board, paramètres, coupe locale/tous les médias, quitter) | Hotkeys de médias actifs (émission socket) |
| Single-instance, autostart, squelette global-shortcuts | Updater signé (clé minisign réelle), vérification au démarrage |
| 10 commandes + 3 événements du contrat bridge (buffer 5 s) | Statut de connexion dynamique dans le tray |
| Updater plugin (stub), capabilities, CSP | Broadcast d'état playback/erreurs vers le board |

## 2. Arborescence

```text
apps/lc-overlay/
  Cargo.toml              # package lc-overlay (lib rlib + bin lc-overlay)
  build.rs                # tauri_build::build()
  tauri.conf.json         # LiveChat / com.livechat — build stable
  tauri.beta.conf.json    # LiveChat Next / com.livechat.next — build bêta side-by-side
  capabilities/board.json # capability de la fenêtre board
  capabilities/overlay.json # capability de la fenêtre overlay
  capabilities/pairing.json # obsolète (fenêtre pairing supprimée)
  icons/icon.png|icon.ico # reprise de spikes/poc-tauri/icons (placeholders Phase 9)
  gen/schemas/            # généré par tauri-build (gitignore : /gen/schemas/)
  web/
    bridge.js             # façade window.livechatOverlay (contrat Tauri 2)
    bridge-test.html      # page de test Phase 0, conservée
    README.md             # consignes bridge Phase 0, conservées
    overlay.html          # placeholder 8a (badge bridge)
    board.html            # placeholder 8a (config JSON via bridge)
    favicon.ico           # évite les asset not found de WebView2
  src/
    main.rs               # windows_subsystem release + appel run()
    lib.rs                # tracing, plugins, setup, run, boucle d'événements
    logfile.rs            # journal sur disque : rotation, masquage des secrets, débit des pages, couche tracing, tests (§16)
    config.rs             # OverlayConfig 16 champs, ConfigStore, normalisations, tests
    display.rs            # DisplayInfo, sélection d'écran, helpers purs, tests
    state.rs              # AppState (config + Ready + buffer + bindings actifs), tests
    events.rs             # noms d'événements, buffer borné + timeout 5 s, tests
    layout_preview.rs     # aperçu en direct de la mise en page (gabarit, échéance 4 s), tests
    placement.rs          # placement de la zone d'affichage à l'écran (début, fin, payloads), tests
    win32.rs              # SEUL module unsafe : styles ex, SetWindowPos topmost, hook de premier plan
    windows.rs            # cycle de vie 2 fenêtres, topmost 2 s, second instance
    tray.rs               # icône + modèle de menu pur + handlers
    device_settings.rs    # réglages appareil retirés du tray (page Paramètres)
    shortcuts/            # réconciliateur des raccourcis globaux (overlay-bridge.md §14.8)
      plan.rs             #   plan pur : priorité, conflits, vérification à la saisie
      registry.rs         #   application au système derrière le trait Registrar
      tests.rs            #   cas épinglés et proptests (faux système)
    updater.rs            # vérification périodique, téléchargement, installation auto au repos (réglage autoUpdate)
    commands.rs           # commandes bridge (config, télémétrie, appairage, médias du board) + 2 commandes update
```

## 3. Build et vérifications

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
$env:CARGO_BUILD_JOBS = '4'

cargo fmt --check -p lc-overlay
cargo clippy -p lc-overlay --all-targets -- -D warnings
cargo test -p lc-overlay
# shell complet avec les assets web, sans installateur :
cd apps/lc-overlay; cargo tauri build --debug --no-bundle
```

Résultats mesurés (2026-11-10) :

- `cargo fmt --check -p lc-overlay` : OK.
- `cargo clippy -p lc-overlay --all-targets -- -D warnings` : OK (0 warning).
- `cargo test -p lc-overlay` : **35 tests, 35 OK** (`config` 17, `display` 8,
  `events` 4, `state` 4, `win32` 2 ; `shortcuts` 1).
- `cargo tauri build --debug --no-bundle` : OK, binaire
  `target/debug/lc-overlay.exe` (23,58 Mo en debug, non significatif du
  binaire release).
- Smoke run du binaire debug (~6 s, aucun crash) : `tray` créé, styles étendus
  overlay appliqués, topmost actif, fenêtre positionnée sur l'écran mémorisé.

### Contrat de lints

Le package n'hérite pas de `[lints] workspace = true` (Cargo interdit de
surcharger `workspace.lints` tout en gardant `lints.workspace = true`) : les
lints du workspace sont recopiés explicitement dans `apps/lc-overlay/Cargo.toml`,
à la seule différence que `unsafe_code = "deny"` remplace `"forbid"` (le module
`win32` est le seul à porter `#![allow(unsafe_code)]`). Les tests unitaires
peuvent utiliser `unwrap/expect/panic` et les littéraux de test via
`#![cfg_attr(test, allow(...))]` dans `lib.rs` : le contrat « pas de
unwrap/expect/panic/dbg » s'applique au code de production.

## 4. Configuration

### 4.1 Chemin forcé et migration

Ordre de résolution (`config::resolve_config_path_from_env`) :

1. variable d'environnement `LIVECHAT_CONFIG_PATH` (tests/diagnostics) ;
2. `%APPDATA%\LiveChat\config.json` — **chemin legacy imposé** (jamais
   `app_config_dir()`, qui renverrait `%APPDATA%\com.livechat\config.json`) ;
3. repli `app_config_dir()/config.json` si `%APPDATA%` est indisponible.

Au démarrage (`lib.rs::prepare_store`) :

- `migrate_from(app_config_dir()/config.json)` : copie unique si le fichier
  forcé n'existe pas encore ;
- `ensure_backup()` : copie `config.json` → `config.json.bak` **une seule fois**,
  avant toute écriture Tauri, pour permettre le rollback Electron ;
- lecture tolérante : fichier absent/corrompu/`[]` → configuration par défaut +
  avertissements (jamais de panic).

> ⚠ Le smoke run 8a a créé `%APPDATA%\LiveChat\config.json.bak` à partir du
> `config.json` Electron existant sur la machine de test (comportement attendu
> de la migration, aucune réécriture du fichier Electron).

### 4.2 Schéma

`OverlayConfig` = les 16 champs legacy exacts (camelCase JSON) :
`displayId`, `displayIndex`, `displayKey`, `displayLabel`, `volume`, `enabled`,
`autoStart`, `guestMode`, `showText`, `serverUrl`, `clientToken`, `clientId`,
`guildId`, `authorName`, `deviceName`, `mediaBindings`, plus `memberships`,
`profileName`, `profileAvatar`, `shortcuts` et `layout` ; `displayHardwareId`
(Tauri seul : identité matérielle EDID, §5) s'ajoute à la sélection d'écran. Les
clés inconnues sont conservées dans `extra` (`#[serde(flatten)]`) pour ne pas
perdre de champ Electron lors d'un rollback.

`Membership` porte un `volume` par guilde (défaut `1.0`, borné `[0,1]`).
`shortcuts = { stop, stopLocal, muteAll, openBoard }` et `layout = { zone: { x,
y, width, height }, align }` sont les clés persistées camelCase des réglages de
l'appareil. Elles sont normalisées à la lecture : accélérateurs trimmés/vides
retirés ; zone en fractions de l'écran choisi, côtés bornés 0,05..1, gardée sur
l'écran et arrondie au 1/10 000 (non finie → écran entier) ; alignement
`center|top|bottom|left|right|top-left|top-right|bottom-left|bottom-right`
(inconnu → `center`). Les anciennes clés `anchor`, `maxWidth`, `maxHeight` et
`margin` sont ignorées.

Normalisations identiques au legacy : volume borné `[0,1]` (non fini → 1),
`autoStart`/`guestMode` seulement si `=== true`, `mediaBindings` trimmés et
entrées vides supprimées. `serverUrl` est **conservé tel quel** dans le fichier :
comme dans le legacy, `normalizeServerUrl` (trim + suppression des `/` finaux)
ne s'applique qu'à l'usage (appairage/connexion).

Projection renderer (`OverlayConfigView`) : `serverUrl`, `clientToken`,
`guildId`, `clientId`, `guestMode`, `showText`, `volume`, `mediaBindings` et
`layout` — `display*`, `enabled`, `autoStart`, `authorName`, `deviceName`,
`shortcuts` et le profil restent côté shell.

La vue complète de la page Paramètres (`SettingsView`) et le contrat
`settings_get` / `settings_set` / `settings_identify_displays` /
`settings_test_media` / `settings_preview_layout` / placement de la zone
(`settings_placement_start`, `settings_placement_cancel`,
`overlay_placement_finish`) sont documentés dans `overlay-bridge.md` §14.
L'aperçu en direct de la mise en page (gabarit, échéance de 4 s) vit dans
`src/layout_preview.rs`, le placement dans `src/placement.rs`.

## 5. Fenêtres

| Label | Taille | Politique |
| --- | --- | --- |
| `overlay` | écran cible plein (2560×1440 ×1.0 dans le POC) | transparente, sans décorations, always-on-top, skip taskbar, focusable=false, click-through, `WS_EX_LAYERED|TRANSPARENT|NOACTIVATE|TOOLWINDOW` |
| `board` | 1400×880 au plus, 4/5 de la zone de travail d'un écran trop petit pour elle, en pixels logiques (min 960×640) ; vignettes par défaut assez étroites pour garder ses 5 colonnes, borne basse du curseur pour ses 7 colonnes à 160 px, jamais sous 128 px (`defaultBoardCardWidth`, `minimumBoardCardWidth`) | centrée, cachée au démarrage ; porte aussi l'appairage et les paramètres ; topmost (au-dessus de l'overlay) seulement tant qu'elle est la fenêtre au premier plan |
| `identify-<index>` | plein écran par moniteur, créée à la demande | transparente, sans décorations, always-on-top, skip taskbar, focusable=false, click-through, affichée sans activation (`SW_SHOWNOACTIVATE`) ; fermée par le shell après 3 s (`settings_identify_displays`) |

Détails d'implémentation :

- `overlay` est positionnée sur l'écran mémorisé, du plus sûr au moins sûr :
  identité matérielle `displayHardwareId` (constructeur, produit et numéro de
  série EDID, `win32::display_hardware_id`) → `displayKey` (`x,y,w,h`, sans
  l'index d'énumération, qui peut changer d'un démarrage à l'autre) → nom du
  périphérique `displayLabel` → clé legacy `x,y,w,h,index` → `displayIndex` →
  primaire → premier. Seules les correspondances sûres sont réécrites dans la
  config (`windows::persist_display_selection`) : un repli (index, primaire,
  premier) et le nom `\\.\DISPLAYn` positionnent l'overlay mais ne
  l'enregistrent jamais, sinon un démarrage où l'écran configuré n'est pas
  encore énuméré remplacerait définitivement le choix de l'utilisateur
  (`display::SelectionSource::is_confident`). Le nom est exclu parce que Windows
  le réattribue entre deux démarrages : le label d'un moniteur peut désigner un
  autre écran, et l'enregistrer « réinitialisait » la sélection sur le principal.
- Chaque tick de la garde topmost compare la géométrie réelle de `overlay`
  (`outer_position` + `inner_size`) aux bornes de l'écran sélectionné
  (`windows::sync_overlay_geometry`, décision pure dans
  `display::next_overlay_geometry`). Après un changement de résolution ou une
  réorganisation des écrans, la fenêtre est replacée et redimensionnée, et la
  clé d'écran mémorisée réécrite puisqu'elle contient la taille : sans cela,
  l'overlay restait à l'ancienne géométrie physique (média décalé, ou hors
  écran donc plus rien d'affiché). Là aussi, seul un écran retrouvé de façon
  sûre est réécrit — mais il l'est même si la géométrie n'a pas bougé
  (auto-réparation de l'identité persistée, par exemple la première fois que
  l'EDID répond).
- Une sélection non sûre ne déplace jamais une fenêtre encore entièrement
  posée sur un écran (`display::is_on_a_display`) : un écran qui manque le temps
  d'une énumération (veille, changement de mode de jeu, DisplayPort renégocié)
  ne doit pas aspirer l'overlay sur le principal, il est retrouvé au tick
  suivant. Cette garde ne s'applique qu'au tick et seulement si la config
  garde une sélection (`display::has_recorded_selection`) : une installation
  neuve, dont la fenêtre est encore au rectangle par défaut (1280×720), adopte
  l'écran de secours. Le démarrage et un choix de l'utilisateur (sélecteur du
  board, menu du tray) adoptent en revanche l'écran résolu tel quel — la fenêtre
  vient d'être créée, ou l'utilisateur vient de désigner l'écran.
- Les libellés viennent de `display::format_settings_label`
  (« Écran 1 — G27q-20 (2560 × 1440, principal) ») et de
  `display::format_display_menu_label` (« Écran 1 - G27q-20 ») : ils préfèrent
  le nom court du moniteur (descripteur EDID 0xFC, lu par
  `win32::display_short_name`, repli sur le `DeviceString` du pilote), jamais
  `displayLabel`. Le sélecteur du board reçoit la clé de l'écran réellement
  occupé (`settings::effective_display_key`, même résolution) et non plus la
  seule clé stockée : une clé périmée n'y apparaît plus comme « Écran
  principal ».
- `apply_overlay_flags` : `set_ignore_cursor_events(true)`,
  `set_focusable(false)`, `set_always_on_top(true)`, `set_skip_taskbar(true)`,
  puis `GetWindowLongPtrW(GWL_EXSTYLE)` + `SetWindowLongPtrW` pour forcer les
  styles Win32, `show()`, `SetWindowPos(HWND_TOPMOST, SWP_NOMOVE|SWP_NOSIZE|
  SWP_NOACTIVATE)`.
- Thread `spawn_topmost_guard` : toutes les 2 s (cadence legacy
  `setInterval(2000)`), `set_always_on_top(true)` + réaffirmation des styles et
  de `HWND_TOPMOST`, jusqu'à ce que la fenêtre disparaisse ; il remet ensuite
  le board au-dessus s'il est au premier plan (et les cartes `identify-*`
  au-dessus du board).
- Placement de la zone (`placement::start`) : tant qu'il dure,
  `apply_window_policies` applique les politiques de placement à `overlay`
  (`set_ignore_cursor_events(false)`, `set_focusable(true)`, topmost, skip
  taskbar, `win32::clear_click_through` retire `WS_EX_TRANSPARENT |
  WS_EX_NOACTIVATE`), la fenêtre est montrée et reçoit le focus, et la garde
  topmost ne réimpose pas les styles click-through. À la fin
  (`placement::finish`), les politiques overlay normales reviennent et la
  fenêtre est masquée si l'overlay est désactivé.
- Plan du board (`windows::board_layer`) : il suit la fenêtre au premier plan
  de Windows (`SetWinEventHook(EVENT_SYSTEM_FOREGROUND)`, installé sur le
  thread principal), pas l'événement Tauri `Focused` : sous Windows celui-ci
  vient de `GotFocus`/`LostFocus` de WebView2, et `LostFocus` n'est pas levé
  quand l'utilisateur active une autre application (le board restait alors
  devant la fenêtre cliquée). Au premier plan → topmost ; sinon, s'il est
  topmost → `set_always_on_top(false)` puis placé juste derrière la nouvelle
  fenêtre au premier plan. Le traitement est toujours posté sur la boucle
  d'événements (`run_on_main_thread` depuis un autre thread) : le hook peut
  être appelé dans une boucle de messages imbriquée où rappeler Tauri n'est
  pas sûr.
- `identify-<index>` : créées par une commande **async**. Une commande
  synchrone tourne sur le thread principal dans le callback IPC de WebView2,
  où construire une fenêtre WebView bloque sous Windows (la commande ne
  revenait jamais). Une fois la fenêtre créée, tao la montre — et la remontre
  après tout changement de style — avec `SW_SHOW`, qui l'active même avec
  `WS_EX_NOACTIVATE` : les cartes sont donc configurées cachées puis montrées
  par `win32::show_without_activation`, sans aucun setter tao ensuite.
- `CloseRequested` sur les 2 fenêtres → `api.prevent_close()` + `hide()` (comme
  l'`auxiliary-window-service` Electron). Seule la fenêtre de la board libérée
  est détruite (voir plus bas).
- La page de la board est cachée avec sa fenêtre (`Webview::hide`, soit
  `SetIsVisible(false)` de WebView2), à la fermeture comme au démarrage caché,
  et remontrée par `show_board` : sans cela WebView2 la croyait visible
  (`document.hidden` restait faux), elle gardait ses minuteries et son rendu
  GPU.
- Board fermée depuis 2 min : sa page demande `board_release`
  (`web/app/core/page-release.js`) et le shell détruit la fenêtre de la board.
  Une WebView cachée, même sur `about:blank`, garde dans le processus GPU de
  WebView2 la dernière image qu'elle a dessinée, avec ses tuiles (~40 Mo) ;
  détruite, elle les rend. Le processus GPU ne rend toutefois la mémoire
  libérée que lorsqu'il dessine, et l'overlay au repos ne dessine rien : 2 s
  puis 10 s après la destruction, le shell envoie `overlay://repaint` et
  l'overlay dessine quelques images d'un pixel presque transparent
  (`web/overlay.js`). Refusé tant que la fenêtre est
  visible (même minimisée : la barre des tâches la rouvre sans passer par
  `show_board`), qu'un envoi de fichier tourne ou qu'un `show_board` est en
  route ; la page attend aussi qu'aucun dialogue, réglage non enregistré,
  aperçu en lecture ni envoi en attente ne la retienne. `show_board`, seule
  porte d'affichage de la board, reconstruit la fenêtre depuis sa
  configuration (`tauri.conf.json`) sur le thread principal, à la position et
  à la taille qu'elle avait (ou agrandie), avant de la montrer
  (`windows::BoardPage`, `windows::board_show_plan`). La vue mémorisée par le tray
  pour l'ancienne page est oubliée à la libération.
- Premier lancement sans guilde : `bootstrap_windows` ouvre la board (elle
  remplace l'ancienne fenêtre d'appairage).
- Single-instance : le plugin est enregistré **en premier** ; une deuxième
  instance transmet `argv`/cwd à l'instance principale puis quitte.
  `--pairing` (compatibilité) comme `--board` ouvrent la board.

## 6. Tray

`TRAY_ID = "main-tray"`, icône = `default_window_icon()` (placeholder Phase 9).
Menu reconstruit via `app.tray_by_id("main-tray").set_menu(...)` après tout
changement (config ou état de connexion). La décision est isolée dans le modèle
pur `tray::menu_model` (testé sans Tauri), puis traduite en items par
`tray::build_menu`.

Ordre et identifiants :

1. `tray.header` — en-tête **désactivé** : `LiveChat — N/M guildes connectées`
   (N = guildes `Connected`, M = guildes appairées) ; sans guilde :
   `LiveChat — aucune guilde`.
2. séparateur
3. `tray.open_board` — Ouvrir la board.
4. `tray.settings` — Paramètres… : ouvre la board puis émet
   `overlay://navigate` avec `{"view":"settings"}`. La vue est aussi mémorisée
   dans `AppState::pending_board_view` (la board peut ne pas être encore
   chargée) et consommée une seule fois par `board_take_pending_view`.
5. `tray.open_logs` — Ouvrir le dossier des journaux : ouvre le dossier du
   journal sur disque dans l'explorateur de fichiers (§16), en le créant s'il
   n'existe pas encore.
6. séparateur
7. `tray.general_mute` — Couper tous les médias ici : cochée = `enabled == false`.
   Pendant cette coupe locale, les cases de guilde sont grisées.
8. `tray.media_mute` — Couper le son des médias : les médias restent affichés,
   sans leur son ; grisée pendant la coupe générale.
9. `tray.guild.<id>` — une case par guilde appairée : cochée = la guilde
   diffuse (non muette), décochée = coupée ici. Le libellé reprend le nom de
   la guilde (repli `Guilde <id>`, troncature à 48 caractères) et ajoute
   ` — <statut>` si elle n'est pas connectée. Le clic passe par
   `commands::set_guild_muted`, partagé avec la commande `guild_set_muted`.
10. séparateur
11. `tray.quit` — Quitter.

Entrées retirées : statut détaillé, Reconnecter, Afficher l'overlay, Ouvrir
LiveChat, Rejoindre, Overlay activé, autostart, texte, écrans, volume et mises à
jour. Les fonctions correspondantes restent dans `device_settings` (publiées,
comportement inchangé) pour la future page Paramètres.

Icône : `show_menu_on_left_click(false)` (le menu s'ouvre au clic droit) ; un
double-clic gauche (`TrayIconEvent::DoubleClick` avec `MouseButton::Left`) ouvre
la board. L'infobulle reste `tray_tooltip`.

## 7. Autostart et coexistence

- Plugin `tauri-plugin-autostart`, arg `--from-autostart` (transmis au
  lancement, exploitable en 8b pour ne pas voler le focus).
- Nom de la valeur `Run` : `autostart_app_name()` = env
  `LIVECHAT_PRODUCT_NAME` sinon `"LiveChat"`.
- **Risque coexistence** : Windows compare les noms de valeur de registre sans
  tenir compte de la casse ; l’Electron utilise déjà
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\livechat`. Activer
  l'autostart Tauri **avant la désinstallation de l'Electron** écraserait cette
  valeur. Mitigation : build bêta avec
  `$env:LIVECHAT_PRODUCT_NAME = 'LiveChat Next'`, ou n'activer l'autostart
  stable qu'après bascule.
- Rappel bundler (POC) : NSIS Tauri crée la clé de désinstallation
  `…\Uninstall\LiveChat` (l'Electron a un GUID) et installe dans
  `%LOCALAPPDATA%\LiveChat` (l'Electron dans `%LOCALAPPDATA%\Programs\livechat`)
  → side-by-side mécaniquement possible, mais même nom dans « Applications et
  fonctionnalités » et même raccourci menu Démarrer `LiveChat.lnk` si le
  productName est identique — d'où la variante `LiveChat Next`.

## 8. Updater

- Plugin `tauri-plugin-updater` + config `plugins.updater.endpoints =
  ["https://github.com/quentingimenez/LiveChat/releases/latest/download/latest.json"]`
  (bêta : `.../releases/download/next/latest.json`).
- `plugins.updater.pubkey` = clé publique minisign du projet (depuis 3.1.1) ;
  détail du fonctionnement, de la clé et de `latest.json` :
  `docs/rust/overlay-release.md` §6 et `docs/rust/overlay-bridge.md` §12.5.

## 9. Global shortcuts

- Accélérateur de rechargement manuel (legacy) :
  `CommandOrControl+Shift+Alt+R` recharge la webview overlay
  (`window.eval("window.location.reload()")`) et journalise.
- `apply_media_bindings(app, bindings, strict, persist)` reproduit la sémantique
  legacy : mode invité → aucun binding ; `strict` → rollback complet si un
  accélérateur est refusé, réponse `{ok, appliedBindings, failedAccelerators}`.
  Les accélérateurs réservés aux raccourcis globaux sont signalés dans
  `failedAccelerators`.
- `shortcuts.stop`, `shortcuts.stopLocal`, `shortcuts.muteAll` et
  `shortcuts.openBoard` sont persistés dans `OverlayConfig.shortcuts`,
  enregistrés au démarrage puis réenregistrés transactionnellement par
  `settings_set`. `stop` envoie `stop.request` à la guilde active ;
  `stopLocal` arrête la lecture sur ce poste ; `muteAll` bascule la pause
  générale exactement comme le tray ; `openBoard` affiche la board et lui donne
  le focus, comme l'entrée de tray « Ouvrir la board » (sans la masquer si elle
  est déjà visible). En cas de refus OS, les anciens raccourcis sont restaurés.
- La capture des raccourcis suit la disposition de l'OS : le renderer déduit la
  touche du code de touche virtuelle Windows (`KeyboardEvent.keyCode`, posé par
  WebView2) et non de `event.code`, qui décrit la position physique US. Sur un
  clavier AZERTY, la touche M (position US « ; ») produit donc bien
  `CommandOrControl+M` au lieu d'être refusée, et les touches de ponctuation
  sont acceptées. Le libellé affiché conserve le caractère réellement tapé (par
  exemple `Ctrl + :` pour `CommandOrControl+Period`) via un cache
  `localStorage` (`livechat.shortcut-labels.v1`) propre à ce poste et à sa
  disposition ; l'accélérateur persisté reste le nom global-hotkey, sans
  libellé.
- Touche seule : un raccourci n'a pas besoin de modificateur (`F13`, `Pause`,
  `num5`, une lettre…), comme dans Soundpad ; le parseur `global-hotkey` et
  `RegisterHotKey` l'acceptent. Une touche seule est captée dans tout Windows
  tant que le raccourci est actif : la saisie prévient (message non bloquant)
  quand la touche tape un caractère (lettre, chiffre, ponctuation, Espace,
  Entrée, Tabulation, Retour arrière), sans la refuser. Échap seul annule la
  saisie et n'est jamais un raccourci (avec un modificateur, il est enregistré) ;
  une touche que `global-hotkey` ne nomme pas reste refusée. Une touche seule
  déjà prise par une autre application remonte comme tout refus de l'OS
  (raccourci perdu).
- Touches acceptées : lettres, chiffres, pavé numérique (y compris ses
  opérateurs), F1–F24, Échap (avec modificateur), Espace, Entrée, Tabulation,
  Retour arrière, Suppr,
  Inser, Début, Fin, Page préc./suiv., les quatre flèches, Impr. écran, Pause,
  Verr. maj./num., Arr. défilé et les touches multimédias. Les touches mortes et
  les symboles que `global-hotkey` ne sait pas nommer (touche française
  `!`/`§`, `VK_OEM_8`) sont refusés avec un message dédié.
- Alt droite : sur un clavier qui la mappe en AltGr (français), la webview la
  reçoit comme `AltGraph` (Ctrl+Alt). La capture la traite comme modificateur et
  enregistre `CommandOrControl+Alt+<touche>` ; l'API Windows `RegisterHotKey`
  (utilisée par le plugin global-shortcut) ne distingue pas Alt gauche et
  droite, donc le raccourci se déclenche aussi avec Ctrl+Alt gauches. Un
  « Alt droite seule » strict imposerait un hook clavier bas niveau, écarté.
- La validation de `settings_set` refuse un accélérateur invalide, en collision
  avec un autre raccourci global, un binding média ou le rechargement manuel.
- Commandes bridge `media_board_get_bindings` / `media_board_set_bindings`,
  `media_board_trigger` / `media_board_stop` opérationnelles sur le socket v2.

## 10. Événements et commandes (contrat bridge)

Événements ciblés (jamais `app.emit`) :

| Nom | Cible | Payload |
| --- | --- | --- |
| `overlay://play` | fenêtre `overlay` | `OverlayPlayPayload` complet + `volume` effectif |
| `overlay://stop` | fenêtre `overlay` | `OverlayStopPayload` |
| `overlay://settings` | fenêtre `overlay` | projection renderer (`OverlayConfigView`, layout compris) |
| `overlay://device-settings` | fenêtre `board` | `SettingsView` complet |
| `overlay://navigate` | fenêtre `board` | `{ "view": "settings" }` (demande du tray) |
| `overlay://placement` | fenêtre `overlay` | `{ "active": true, "layout" }` au début d'un placement, `{ "active": false }` à la fin |
| `overlay://repaint` | fenêtre `overlay` | aucun ; 2 s et 10 s après la destruction de la board libérée, pour que le processus GPU rende sa mémoire |

Le volume effectif ajouté à `overlay://play` vaut volume général × volume de la
guilde propriétaire du média. `overlay://settings` porte aussi `guildVolumes`
(volume de chaque guilde rejointe) : à chaque changement de réglage, le renderer
recalcule le volume effectif du média en cours et l'applique immédiatement. Le
`volume` du `play` ne sert que de repli quand les réglages ne décrivent pas la
guilde (payload antérieur, guilde absente).

Bufferisation (décision §8.1 de `overlay-bridge.md`) : tant que l'overlay n'a
pas appelé `overlay_renderer_ready`, les événements play/stop sont coalescés
(durée bornée à 2 : dernier play + dernier stop), puis rejoués dans l'ordre au
handshake ; timeout de 5 s → purge + `warn`. `overlay://settings` et
`overlay://device-settings` sont émis immédiatement.

Commandes exposées (via `tauri::generate_handler!`) :
`overlay_get_config`, `overlay_renderer_ready`, `overlay_report_error`,
`overlay_log`, `overlay_report_playback_state`, `overlay_report_playback_stop`,
`pairing_consume`, `media_board_get_bindings`, `media_board_set_bindings`,
`media_board_trigger`, `media_board_stop`, `media_board_stop_local`, `overlay_check_updates`,
`overlay_install_update`, `open_repository`, `board_take_pending_view`, `board_release`, `settings_get`,
`settings_set`, `settings_identify_displays`, `settings_test_media`,
`settings_preview_layout`, `settings_placement_start`,
`settings_placement_cancel`, `overlay_placement_finish` et les commandes de
guildes / upload. `guild_media_url` est supprimé : les URL média
signées arrivent directement dans les éléments du board.

`bridge.js` (façade Tauri 2) détecte `__TAURI_INTERNALS__.invoke` puis
`__TAURI__.core.invoke` ; `app.withGlobalTauri: true` est activé, `core:default`
couvre les commandes applicatives (hors ACL) et les événements.

## 11. Capabilities et CSP

`capabilities/board.json` et `capabilities/overlay.json` — une capability par
fenêtre (`windows: ["board"]` / `["overlay"]`), permissions `core:default`
minimales. Les fenêtres `identify-<index>` n'ont aucune capability : elles
n'appellent aucune commande IPC et affichent uniquement leur page locale.
`capabilities/pairing.json` n'est plus utilisé depuis la suppression de la
fenêtre d'appairage (il reste à supprimer).

Chaque capability ne demande que `core:default` (aucun accès `fs`, `shell` ou
`opener`) : une page ne peut ouvrir aucun process externe. Le shell en ouvre
deux lui-même, sur une cible que les pages ne choisissent pas : le dépôt du
projet (`open_repository`) et le dossier des journaux (entrée du tray, §16).

CSP (`tauri.conf.json`) :

```text
default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline';
img-src 'self' asset: http://asset.localhost data:; media-src 'self' blob:;
connect-src 'self' ipc: http://ipc.localhost;
frame-src https://platform.twitter.com; object-src 'none'
```

En 8b, `connect-src` et `media-src` devront être élargis avec `{API_URL}` et
`{WS_API_URL}` injectées depuis la config (cf. §8.2 d'`overlay-bridge.md`), les
URLs média restant verbatim. Origine WebView : `http://tauri.localhost` (pas de
`useHttpsScheme`), donc le serveur devra autoriser cette origine en CORS
(action Phase 3).

## 12. Variante bêta et packaging

- `tauri.beta.conf.json` : `productName = "LiveChat Next"`,
  `identifier = "com.livechat.next"`, version `3.0.0-beta.1`, endpoint updater
  `next`.
- Build bêta :
  `cargo tauri build --config tauri.beta.conf.json` (avec
  `$env:LIVECHAT_PRODUCT_NAME = 'LiveChat Next'` pour une clé Run distincte).
- Bundle stable : NSIS, `installMode: currentUser`,
  `webviewInstallMode.downloadBootstrapper`, icônes placeholder.
- Installateur NSIS vérifié au POC (2,0 Mo, démarrage release 436 ms) ; le
  binaire release 8a n'a pas été produit (hors critère 8a) mais la config est
  identique à celle du POC.

## 13. Écarts, risques et limites connues

1. `displayId` (identifiant Electron du moniteur) n'est pas résolu : la
   sélection utilise `displayHardwareId`/`displayKey`/`displayLabel`/
   `displayIndex`/primaire, la clé legacy `x,y,w,h,index` restant acceptée le
   temps de la migration ; la clé de géométrie n'inclut plus l'index
   d'énumération.
2. `pairing_consume` est opérationnel et la board porte l'appairage ; la
   fenêtre `pairing` a été retirée.
3. `media_board_trigger/stop` sont branchés sur le client WebSocket v2 ;
   `socket_unavailable` signale désormais une guilde/superviseur indisponible.
4. Updater : actif depuis 3.1.1 (vérification au démarrage, à chaque
   ouverture/fermeture de board, puis toutes les 15 min ; échec retenté après
   60 s avec backoff plafonné à 15 min. Installation automatique zéro clic dès
   que l'overlay est libre — board fermée ou minimisée, aucun média, aucun
   envoi — et immédiatement au lancement même board ouverte ; débrayable par
   `autoUpdate`, bandeau de board seulement quand elle est désactivée).
5. Tray : en-tête N/M guildes connectées, sans version serveur détaillée.
6. `serverUrl` non normalisé à l'écriture (parité legacy volontaire).
7. Autostart : collision potentielle de la valeur `Run` `livechat` avec
   l'Electron (voir §7).
8. Le shell 8a affiche `show()` l'overlay au démarrage (transparent) même avant
   le handshake renderer : conforme au comportement « overlay toujours prêt »,
   mais le renderer définitif devra gérer l'état vide.
9. Le smoke run a écrit `%APPDATA%\LiveChat\config.json.bak` (migration, §4.1).
10. `gen/schemas/` est généré par tauri-build et ignoré via
    `apps/lc-overlay/.gitignore`.
11. Limitation plateforme héritée du POC : le topmost ne couvre pas le vrai
    plein écran exclusif (comme Electron) ; repli documenté dans le plan.

## 14. Checklist Phase 8b

- [ ] Client WS `tokio-tungstenite 0.29` : connexion depuis `serverUrl` +
      `clientToken`, backoff, événements protocole v2 → `overlay://play/stop`.
- [ ] Host bridge : brancher `overlay_renderer_ready` (flusher le buffer),
      `overlay_report_*` → télémétrie/socket, `pairing_consume` → appairage HTTP
      réel + `normalizeServerUrl`.
- [ ] Renderer : copier `overlay/renderer/**` (HTML/CSS/JS existants) dans
      `web/overlay.html`, `web/board.html` et brancher `bridge.js` (script
      classique, `<head>`, avant les modules).
- [ ] Hotkeys médias actifs : `media_board_trigger/stop` → socket, feedback
      `failedAccelerators` réel.
- [ ] Cibles `overlay://settings` après `overlay_renderer_ready` + à chaque
      changement de config (toggles tray, écran, volume).
- [ ] CSP élargie `{API_URL}`/`{WS_API_URL}` ; CORS serveur pour
      `http://tauri.localhost`.
- [x] Updater : clé minisign réelle, `latest.json`, check au démarrage, à
      l'ouverture/fermeture de la board puis toutes les 15 min, retry 60 s avec
      backoff ; installation automatique zéro clic dès que l'overlay est libre,
      immédiate au lancement (repli à la fermeture), réglage `autoUpdate` et
      bandeau de board quand elle est désactivée.
- [ ] Single-instance : `--board`/`--from-autostart` (et `--pairing` en
      compatibilité) et remontée au board.
- [ ] Coexistence bêta : build `tauri.beta.conf.json` + `LIVECHAT_PRODUCT_NAME`,
      test side-by-side avec l'Electron, migration/rollback `.bak`.

## 15. APIs exactes à réutiliser (Phase 8b et suivi)

Win32 (module `src/win32.rs`, seul `unsafe` autorisé) :

```rust
GetWindowLongPtrW(hwnd, GWL_EXSTYLE)                  // styles étendus
SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED
    | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0,
    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)
```

Tauri 2.12 : `WebviewWindow::set_ignore_cursor_events(true)`,
`set_focusable(false)`, `set_always_on_top(true)`, `set_skip_taskbar(true)`,
`show()`, `hide()`, `set_size`/`set_position` (physiques), `hwnd()`,
`app.available_monitors()` / `primary_monitor()`, `app.get_webview_window`,
`AppHandle::tray_by_id`, `Emitter::emit_to(EventTarget::labeled(...))`,
`tauri_plugin_global_shortcut::{Builder, GlobalShortcutExt, Shortcut}`,
`tauri_plugin_autostart::{Builder, ManagerExt}`, `tauri_plugin_updater::UpdaterExt`.

Tout ajout devra conserver : `#![deny(unsafe_code)]` hors `win32`,
`clippy -D warnings`, `cargo fmt --check`, tests unitaires et
`cargo tauri build --debug --no-bundle`.

## 16. Journal sur disque

Le build release n'a pas de console : sans fichier, rien ne reste d'un incident
sur le PC d'un membre. Le module `src/logfile.rs` écrit donc un journal, ouvert
depuis le tray (« Ouvrir le dossier des journaux »).

### 16.1 Emplacement

Un dossier par produit, à côté des données WebView du même produit :

| Produit | Dossier |
| --- | --- |
| LiveChat (stable) | `%LOCALAPPDATA%\com.livechat\logs` |
| LiveChat Next (bêta) | `%LOCALAPPDATA%\com.livechat.next\logs` |
| build de développement (`debug_assertions`) | `%LOCALAPPDATA%\com.livechat\logs-dev` |
| instance isolée (`LIVECHAT_CONFIG_PATH`) | `logs` à côté du fichier de configuration |

Sans `%LOCALAPPDATA%` (hors Windows), le dossier temporaire le remplace.
Résolution : `logfile::resolve_log_dir`.

### 16.2 Taille bornée

- `overlay.log` est le fichier en cours ; il ne dépasse jamais 1 Mio
  (`MAX_FILE_BYTES`). Une ligne qui le ferait dépasser déclenche une rotation :
  `overlay.log` devient `overlay.1.log`, `overlay.1.log` devient
  `overlay.2.log`, et l'ancien `overlay.2.log` est supprimé
  (`KEPT_ARCHIVES = 2`). Le dossier pèse donc au plus 3 Mio.
- La taille est relue sur le disque à chaque ligne : les lignes d'un autre
  process (deuxième instance qui va quitter) comptent.
- Un ancien fichier qui ne peut pas être déplacé (verrouillé, dossier à sa
  place) reste où il est et la rotation continue. Si c'est le fichier en cours
  qui ne peut pas être déplacé, il est vidé : la borne tient dans tous les cas.
- Une erreur d'écriture (dossier en lecture seule, disque plein, dossier
  supprimé) perd la ligne et rien d'autre : l'app démarre et joue, et la ligne
  suivante rouvre le fichier. Rien n'est créé avant la première ligne.

### 16.3 Contenu

Une ligne par événement : horodatage UTC, niveau, source entre crochets.

```text
2026-12-04T10:15:30.123Z INFO  [shell] lc_overlay::net::ws: stop reçu reason=Some(User) guild_id=123
2026-12-04T10:15:30.124Z INFO  [shell] lc_overlay::events: événement remis à la page overlay event=overlay://stop job_id=ab12
2026-12-04T10:15:31.001Z ERROR [overlay] renderer_console_error: [lc-overlay-bridge] listener overlay://stop jobId=ab12 en erreur : TypeError: …
2026-12-04T10:15:32.870Z WARN  [overlay] media_diagnostic: [OVERLAY] Media element stalled jobId=ab12 kind=video …
```

- `[shell]` : les événements `tracing` du shell. Le fichier a son propre
  filtre, indépendant de `RUST_LOG` (qui ne règle que la console des builds de
  développement) : `info` et au-dessus pour `lc_overlay`, `warn` et au-dessus
  pour les autres crates. Les lignes `info` racontent la lecture : démarrage et
  sortie, connexion (`welcome reçu`, `nouvelle tentative de connexion`), `play
  reçu`, `stop reçu`, remise de l'événement à la page ou mise en attente
  (`events::deliver_or_buffer`), arrêt demandé par un raccourci ou par la
  board, fin de lecture signalée par la page (ou ignorée, avec la raison).
- `[overlay]` et `[board]` : les lignes des pages, sous le label de la fenêtre
  qui appelle (jamais un texte choisi par la page). Elles arrivent par
  `overlay_report_error` (erreur non capturée, promesse rejetée, `console.error`,
  échec de rendu : écrite ici puis relayée au serveur comme avant) et par
  `overlay_log` (journal seul : erreurs et blocages d'un élément média, et les
  `console.error` au-delà des 20 relayés au serveur par chargement de page).
  Une erreur levée dans un écouteur du bridge passe par `console.error` et
  nomme son événement, son job et sa pile.

### 16.4 Garde-fous

Toute ligne, du shell comme d'une page, passe par `logfile::sanitize` :

- **Secrets** : une URL perd son utilisateur, sa query et son fragment
  (`https://hôte/overlay/media/a1?***` : pas de `sig` d'URL signée, pas de
  jeton) ; la valeur d'une clé dont le nom contient `token`, `secret`,
  `password`, `authorization`, `cookie`, `signature`, ou vaut `sig`, est
  remplacée par `***`, comme le mot qui suit `Bearer` et la valeur de
  `code: …` / `"code":"…"` (code d'appairage d'un payload affiché). `code=…`
  (code d'erreur ou de fermeture) et les valeurs `true`/`false`/`yes`/`no`
  restent lisibles.
- **Une ligne par événement** : un saut de ligne devient `\n` en clair, tout
  autre caractère de contrôle une espace ; un texte ne peut pas fabriquer une
  seconde ligne.
- **Longueur** : 4 000 caractères par ligne, 2 000 pour le message d'une page,
  64 pour son code et son identifiant de job (lettres, chiffres, `_ - . :`).
- **Débit des pages** : chaque fenêtre a 30 lignes d'avance puis une ligne
  toutes les 10 s (`PAGE_BURST`, `PAGE_REFILL`) ; les lignes refusées sont
  comptées et annoncées par la ligne suivante (`N lignes de cette page
  ignorées`).

Rien de ce journal n'est envoyé au serveur.
