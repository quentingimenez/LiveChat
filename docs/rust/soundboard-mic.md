# Micro de la soundboard (P2)

La soundboard joue les sons du board **dans le micro de l'utilisateur**. Un effet audio
Windows (APO) posé sur le micro mélange les sons que l'overlay lui envoie à la voix. Rien ne
change dans Discord ni dans les jeux : ils lisent le micro comme avant.

Ce document décrit ce que la P2 livre : l'APO, son assistant d'installation, la section de
réglages de l'overlay, l'installeur et la CI. Le prototype et ses constats sont dans
[`poc-mic-apo-report.md`](poc-mic-apo-report.md) ; la mémoire partagée est décrite dans
`crates/lc-mic-ring`.

## Les pièces

| Pièce | Rôle |
|---|---|
| `crates/lc-mic-ring` | Contrat partagé : disposition de la mémoire partagée, lecture côté APO, écriture côté overlay, nom et SDDL de la section, constantes d'installation (`install.rs` : CLSID, version, clés de registre, dossiers) |
| `crates/lc-mic-apo` | La DLL chargée par `audiodg.exe` : un APO dans le slot **MFX**, objet COM agrégeable écrit à la main |
| `apps/lc-mic-setup` | L'assistant lancé en administrateur : `install`, `uninstall`, `repair`, `status`, `disable`, `enable` |
| `crates/lc-win-audio` | Les appels Windows de l'overlay : liste des micros, SID de l'utilisateur, lancement élevé, ouverture de la section (`MicLink`) |
| `apps/lc-overlay/src/soundboard/mic_setup.rs` | Les commandes `mic_setup_status`, `mic_setup_run`, `mic_test_sound` de la fenêtre board |
| `web/app/core/mic-setup.js`, `web/app/views/mic-settings.js` | La section « Micro (soundboard) » de la page Paramètres |

L'overlay ne contient toujours pas d'`unsafe` hors de `win32.rs` : tout l'`unsafe` audio est
dans `lc-win-audio`, `lc-mic-apo` et l'assistant.

## L'APO

- **Slot MFX** (effet de mode) : le slot EFX n'est jamais instancié sur les micros testés.
- **Agrégation** : le moteur audio crée l'APO agrégé. `#[implement]` de windows-rs refuse
  l'agrégation, et un refus fait échouer l'ouverture du micro dans l'application : l'objet COM
  est écrit à la main (`com.rs`) et accepte toujours d'être agrégé.
- **Section partagée** `Global\LiveChat.MicRing.v1` : créée par l'APO (LocalService) au premier
  flux ouvert, handle gardé ouvert pour toute la vie d'audiodg. La SDDL donne la lecture et
  l'écriture au seul utilisateur enregistré à l'installation, et un label d'intégrité moyenne
  refuse les processus en basse intégrité.
- **Micro intact par défaut** : sans producteur vivant (battement de plus de 250 ms), si le
  format n'est pas du float, si le slot ne peut pas être pris, ou si l'interrupteur `Disabled`
  est posé, le micro passe bit pour bit.
- **Aucune allocation dans `APOProcess`** et pas de panique : lints anti-indexation et
  anti-débordement, mémoire partagée traitée comme hostile (bornes, NaN, gain borné).
- **Version** : `APO_VERSION` (`lc-mic-ring/src/install.rs`). Le test `tests/version_pin.rs`
  épingle l'empreinte du code de l'APO et du contrat : changer ce code sans incrémenter la
  version le fait échouer. Une nouvelle version demande « Réparer » (une invite UAC) ; une
  mise à jour de l'overlay seule n'en demande pas.
- **Journal** : `C:\ProgramData\LiveChat\MicApo\apo.log` (1 Mo, puis `apo.old.log`), seulement
  si le dossier existe (l'assistant le crée).

## L'assistant `lc-mic-setup`

L'overlay le lance en administrateur (`ShellExecuteExW` `runas`, une invite UAC rattachée à
la fenêtre board) et attend son code de sortie. `status` tourne sans élévation.

| Commande | Effet |
|---|---|
| `install --endpoint <id> --sid <SID>` | Copie la DLL dans `Program Files\LiveChat\MicApo\lc_mic_apo-v<ver>-<sha>.dll`, enregistre le CLSID, écrit le point de capture, redémarre le son |
| `uninstall` | Remet le point de capture d'origine, désenregistre, supprime la DLL et les dossiers |
| `repair` | `install` de nouveau sur le micro et l'utilisateur enregistrés |
| `status` | État en lignes `clé=valeur` (`lc_mic_setup::status`) ; code 0 si quelque chose est installé, 4 sinon |
| `disable` / `enable` | Interrupteur `Disabled` : l'APO laisse passer le micro |

Codes de sortie : `lc_mic_setup::cli::Exit` (0 OK, 2 usage, 3 non élevé, 4 rien d'installé,
5 point de capture invalide, 6 DLL absente, 7 registre, 8 fichiers, 9 services).

### Ce que l'installation change

- **Point de capture** (`MMDevices\Audio\Capture\{guid}\FxProperties`) : le changement est
  calculé par une fonction pure (`plan.rs`) puis écrit. Notre CLSID est ajouté **en dernier**
  dans la liste MFX composite (`{d04e05a6-…},14`), après les effets du fabricant qui restent en
  place ; le mode par défaut est ajouté aux modes MFX ; « Améliorations audio » est réactivé.
  Les valeurs d'origine sont sauvegardées dans `HKLM\SOFTWARE\LiveChat\MicApo\Backup` **avant**
  l'écriture.
- **Désinstallation** : seules nos traces sont retirées. Notre CLSID est toujours enlevé ; le
  mode par défaut et la réactivation des améliorations ne sont annulés que si nous les avions
  ajoutés et que personne ne les a changés depuis. Les ajouts d'un tiers restent.
- **Réparation** : réinstaller garde les valeurs d'origine sauvegardées, sauf celles qu'un
  tiers (une mise à jour du pilote) a réécrites depuis l'installation : les siennes deviennent
  les valeurs d'origine, et la désinstallation les remet.
- **Clé d'installation** `HKLM\SOFTWARE\LiveChat\MicApo` : `UserSid`, `DllPath`, `ApoVersion`,
  `Endpoint`, `Backup`, `Disabled`.
- **Services** : un changement des clés du point de capture redémarre AudioEndpointBuilder
  puis Audiosrv ; une nouvelle DLL, une classe COM enregistrée de nouveau (réparation) ou
  l'interrupteur seul redémarre Audiosrv, sans quoi audiodg ne charge pas l'APO dans les flux
  déjà ouverts. Une réinstallation identique ne redémarre rien. Les services dépendants qui
  tournaient sont relancés. Pendant ce temps (quelques secondes), le son du PC
  coupe : la section de réglages le dit avant chaque action.
- **Sécurité** : outils système appelés par chemin absolu, dossiers connus résolus par l'API
  (`SHGetKnownFolderPath`), ACL posées sur les dossiers (Administrateurs et SYSTEM en contrôle
  total, lecture pour les autres ; les droits qu'un utilisateur aurait laissés sur un dossier
  créé avant l'assistant sont retirés), point de réparation refusé, SID validé avant d'entrer dans
  la SDDL.

## La section « Micro (soundboard) »

Dans **Paramètres**, après « Son » :

- **État** : non installé, installé sur tel micro, micro débranché, réparation nécessaire,
  désactivé, reste d'installation.
- **Micro** : les micros actifs (le micro par défaut est marqué). Choisir un autre micro que
  celui de l'installation propose « Déplacer sur ce micro ».
- **Composant** : Installer, Réparer, Déplacer, Désactiver ou Réactiver, Retirer. Chaque
  action demande l'accord administrateur et redémarre le son.
- **Son de test** : un carillon de 0,7 s (−10 dBFS) écrit dans l'anneau, entendu par toute
  application qui lit le micro. Si aucune application n'utilise le micro, la section le dit ;
  si le micro se ferme pendant le carillon, il s'arrête. Un seul son de test ou une seule
  action à la fois.

L'assistant est cherché dans le dossier `mic/` des ressources de l'installeur, puis à côté de
l'exécutable (build de développement : `cargo build -p lc-mic-setup -p lc-mic-apo` met les deux
dans `target/`). Sans assistant, la section l'indique et ne propose rien.

## Installeur

- `apps/lc-overlay/scripts/build-mic.ps1` construit la DLL et l'assistant en release, CRT
  statique (`+crt-static`, cible `x86_64-pc-windows-msvc`, dossier `target/mic`), les copie dans
  `apps/lc-overlay/mic/` et vérifie dans leur table d'imports qu'aucun ne dépend du runtime C.
- `tauri.mic.conf.json` les place dans le dossier `mic/` de l'installation. Il s'ajoute aux
  autres configurations : `cargo tauri build --config tauri.unsigned.conf.json --config
  tauri.mic.conf.json` (CI), et `release-build.ps1` pour les deux canaux. `tauri.conf.json`
  n'en dépend pas, pour qu'un `cargo build` de l'overlay marche sans ces fichiers.
- `installer-hooks.nsh` : à la désinstallation de l'overlay (pas lors d'une mise à jour), si
  `lc-mic-setup status` trouve une installation, il lance `lc-mic-setup uninstall` en
  administrateur. Un PC qui n'a jamais réglé le micro n'a aucune invite UAC. Si l'utilisateur
  refuse l'invite, le composant reste ; il laisse passer le micro tant qu'aucun overlay ne
  l'alimente.

## CI

- `rust` / **clippy (windows)** : le code Windows (APO, assistant, `lc-win-audio`, appels de
  l'overlay) est absent du clippy Linux.
- `rust` / **test (windows-latest)** :
  - les tests de l'APO chargent la vraie DLL (`tests/dll.rs`) et vérifient qu'`APOProcess`
    n'alloue rien (`tests/no_alloc.rs`). Ils lisent leur configuration sur une HKLM redirigée
    vers une clé volatile de HKCU (`tests/common`) : la section est créée avec la SDDL et le
    SID de l'utilisateur du test, comme pour le vrai, l'interrupteur `Disabled` laisse passer
    le micro bit pour bit, `Initialize` ne lit que les octets reçus (page de garde) et un APO
    libéré rend son slot ;
  - ceux de l'assistant (`apps/lc-mic-setup/src/win/`) exécutent le vrai code du registre et
    les commandes de bout en bout, sans élévation, sur une HKLM redirigée vers une clé jetable
    de HKCU (`RegOverridePredefKey`, `win/fake.rs`) : installer, réinstaller, changer de DLL,
    déplacer, retirer, réparer, désactiver, état, échecs à chaque étape. Fichiers, services et
    journal passent par le trait `System`, enregistré dans les tests (`win/tests.rs`) ; les
    fonctions de fichiers tournent dans un dossier temporaire, le redémarrage des services sur
    un gestionnaire simulé. Seule l'option `REG_OPTION_BACKUP_RESTORE`, qui demande les
    privilèges d'un assistant élevé, est remplacée par l'option simple dans les tests. Les
    dossiers du journal sont créés pour de bon dans un dossier temporaire : sur le runner,
    élevé, le test vérifie leur propriétaire et leurs droits exacts ; sans élévation, que le
    refus du changement de propriétaire est signalé avant tout changement de droits. Un
    second test, donnant le dossier à l'utilisateur courant, vérifie partout que les droits
    plantés avant l'assistant disparaissent ;
  - ceux de `lc-win-audio` ouvrent une section `Local\` (`LocalSection`), vérifient qu'elle
    vit jusqu'à son dernier handle, comparent le découpage de la ligne de commande avec
    celui de Windows, et lancent des programmes par `ShellExecuteExW` (le verbe `open` à la
    place de `runas`) en vérifiant qu'aucune fenêtre d'erreur n'apparaît ;
  - ceux de l'overlay jouent le son de test dans une `LocalSection` lue comme audiodg la lit
    (jamais dans le vrai micro), et lisent l'état avec un assistant simulé.
- `overlay-tauri` : construit le composant, l'embarque, vérifie après installation que
  l'assistant tourne sur un Windows propre (`status` → 4) et que le dossier `mic/` disparaît à
  la désinstallation.
- En local, `cargo xtask verify` tourne dans Coder (Linux) ; son étape clippy lancée sur le PC
  Windows est le job **clippy (windows)**.

## Matrice manuelle

Ce que les tests ne peuvent pas exécuter : l'invite UAC, les privilèges de sauvegarde et de
restauration (le propriétaire Administrateurs posé par `icacls` n'est vérifié que par la CI,
dont le runner est élevé), le vrai redémarrage d'Audiosrv et le chargement de l'APO par audiodg sur un micro réel. À refaire à la main sur un vrai PC à chaque changement de
l'APO ou de l'assistant (elle demande l'accord administrateur et redémarre le son) :

| Essai | Attendu |
|---|---|
| Installer depuis la section, sur un micro matériel | Une invite UAC, son coupé quelques secondes, état « Installé sur … » |
| Son de test, Discord ouvert sur ce micro | Le carillon s'entend dans le test micro de Discord |
| Son de test, aucune application sur le micro | Message « Aucune application n'utilise le micro » |
| Overlay tué pendant un son | Le micro repasse tel quel en moins de 300 ms |
| Désactiver puis Réactiver | Micro intact, puis soundboard de nouveau entendue |
| Déplacer sur un autre micro | Le premier micro retrouve ses valeurs d'origine |
| Retirer | FxProperties identiques au relevé d'avant l'installation ; DLL et clés supprimées |
| Désinstaller l'overlay avec le composant installé | Une invite UAC, puis composant retiré |
| Micro avec un effet du fabricant (MFX composite déjà rempli) | Effet du fabricant conservé, le nôtre ajouté après |
| Client en mode RAW | Le son de la soundboard n'est pas injecté (limite connue du slot MFX) |
| Chrome WebRTC, OBS, enregistreur vocal | Soundboard entendue |
| Veille puis réveil, débranchement puis rebranchement | Micro intact, l'APO reprend |
| `{b3f8fa53-0004-438e-9003-51a46e139bfc},9` | Relever tout `Properties` avant et après un cycle sur un micro inutilisé, pour attribuer cette valeur (voir le rapport P0) |

### Volume des sons dans le micro et vu-mètre

Ce que les tests ne peuvent pas exécuter : une vraie voix apprise par l'APO, le volume du micro
réglé dans Windows, l'indicateur de micro de Windows et un ami qui écoute sur Discord. À refaire
à la main à chaque changement du gain, de la voix apprise, du vu-mètre ou des aperçus (voir
[`soundboard-engine.md`](soundboard-engine.md), « Volume des sons dans le micro »), en mode
« Suivre ma voix » sauf mention contraire :

1. Discord en vocal sur le micro équipé, parler une minute → « Ta voix : … LUFS » apparaît
   dans les réglages (après environ 20 s de parole) et le gain appliqué suit
   (voix − référence des sons + écart).
2. Baisser le volume du micro dans Windows, puis parler quelques minutes → l'estimation baisse
   et le gain appliqué monte d'autant (au plus +12 dB).
3. Passer en mode « Fixe », puis parler ou changer le volume du micro → le gain appliqué reste
   le réglage fixe.
4. Aucune application sur le micro, ouvrir les réglages → l'indicateur de micro de Windows
   s'allume ; quitter la page → il s'éteint.
5. Sur la page des réglages, réduire le tableau → l'indicateur s'éteint en 2 s environ ;
   restaurer le tableau → le vu-mètre revient (au focus) et l'indicateur se rallume.
6. Sur la page des réglages, cacher le tableau dans la zone de notification → l'indicateur
   s'éteint.
7. « ▶ Jouer » avec « Écouter dans le casque » coupé, Discord en vocal → le son s'entend dans
   le casque, un ami sur Discord n'entend rien, la barre « Soundboard » bouge.
8. Un vrai son joue pendant un aperçu → l'ami n'entend que le vrai son.
9. L'enregistreur de replay actif pendant tous ces essais → le replay sauvegardé a ses pistes
   A1 et A2, et aucune ne contient d'aperçu.
10. Démarrer avec un ancien `config.json` dont la section `soundboard` a `micVolume: 0` →
    un ancien réglage en % est ignoré : « Suivre ma voix » à 0 dB.
11. Ouvrir les réglages et rester silencieux une minute, micro ouvert → l'estimation de la
    voix ne change pas (pas de « Ta voix » sans estimation déjà apprise).
12. Discord en vocal en push-to-talk, sans appuyer, plusieurs minutes, en jouant et en tapant
    au clavier, puis avec un ventilateur allumé près du micro → l'estimation de la voix ne
    change pas.
13. Jouer un son stéréo large (côtés très différents) → la barre « Soundboard » suit ce
    qu'un ami entend sur Discord, pas plus fort.
