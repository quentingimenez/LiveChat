# Micro de la soundboard (P2)

La soundboard joue les sons du board **dans le micro de l'utilisateur**. Un effet audio
Windows (APO) posé sur le micro mélange les sons que l'overlay lui envoie à la voix. Rien ne
change dans Discord ni dans les jeux : ils lisent le micro comme avant. L'APO peut être posé
sur plusieurs micros à la fois : la soundboard part dans chacun.

Ce document décrit ce que la P2 livre : l'APO, son assistant d'installation, la section de
réglages de l'overlay, le bandeau de l'onglet Soundboard, l'installeur et la CI. Le prototype
et ses constats sont dans [`poc-mic-apo-report.md`](poc-mic-apo-report.md) ; la mémoire
partagée est décrite dans `crates/lc-mic-ring`.

## Les pièces

| Pièce | Rôle |
|---|---|
| `crates/lc-mic-ring` | Contrat partagé : disposition de la mémoire partagée, lecture côté APO, écriture côté overlay, nom et SDDL de la section, constantes d'installation (`install.rs` : CLSID, version, clés de registre, dossiers) |
| `crates/lc-mic-apo` | La DLL chargée par `audiodg.exe` : un APO dans le slot **MFX** (ou **GFX** sur un micro sans modes de traitement), objet COM agrégeable écrit à la main |
| `apps/lc-mic-setup` | L'assistant lancé en administrateur : `install`, `uninstall`, `repair`, `status`, `disable`, `enable` |
| `crates/lc-win-audio` | Les appels Windows de l'overlay : liste des micros (branchés ou non) et suivi de leurs changements (`CaptureWatch`), SID de l'utilisateur, lancement élevé, ouverture de la section (`MicLink`) |
| `apps/lc-overlay/src/soundboard/mic_setup.rs` | Les commandes `mic_setup_status`, `mic_setup_run`, `mic_test_sound` de la fenêtre board |
| `web/app/core/mic-setup.js`, `web/app/core/mic-state.js`, `web/app/views/mic-settings.js` | La section « Micro (soundboard) » de la page Paramètres et le bandeau de l'onglet Soundboard, qui partagent l'état lu |

L'overlay ne contient toujours pas d'`unsafe` hors de `win32.rs` : tout l'`unsafe` audio est
dans `lc-win-audio`, `lc-mic-apo` et l'assistant.

## L'APO

- **Slot MFX** (effet de mode) : le slot EFX n'est jamais instancié sur les micros testés.
- **Slot GFX** (effet post-mix, valeur unique `{d04e05a6-…},2`), pour un micro dont le pilote
  ne déclare aucun mode de traitement : Windows n'y monte pas la chaîne par mode (MFX, EFX),
  seulement la chaîne GFX. Constaté le 2026-12-11 sur Steam Streaming Microphone (pilote
  dérivé de l'exemple MSVAD, `KSPROPERTY_AUDIOSIGNALPROCESSING_MODES` renvoie
  `ERROR_SET_NOT_FOUND`) : notre CLSID dans la liste MFX composite n'était jamais chargé,
  alors qu'en GFX l'APO se charge (`LockForProcess`, 1 canal, 44,1 kHz).
- **Agrégation** : le moteur audio crée l'APO agrégé. `#[implement]` de windows-rs refuse
  l'agrégation, et un refus fait échouer l'ouverture du micro dans l'application : l'objet COM
  est écrit à la main (`com.rs`) et accepte toujours d'être agrégé.
- **Section partagée** `Global\LiveChat.MicRing.v2` : créée par l'APO (LocalService) au premier
  flux ouvert, handle gardé ouvert pour toute la vie d'audiodg. La SDDL donne la lecture et
  l'écriture au seul utilisateur enregistré à l'installation, et un label d'intégrité moyenne
  refuse les processus en basse intégrité. Le nom porte la version de la disposition
  (`LAYOUT_VERSION`) : l'APO d'une version précédente crée l'ancienne section, que l'overlay ne
  trouve pas, et la section de réglages demande « Réparer ». L'en-tête porte aussi, après la
  version, une empreinte de la disposition (`LAYOUT_HASH`, calculée à la compilation : nom,
  position et taille de chaque champ, tailles qui placent les slots et les anneaux, et constantes
  du protocole `PROTOCOL` : bits du bail, de `playing` et de `tap_owner`, codage `f32` du gain et
  des échantillons, unité de l'horloge, délais des battements, nom d'un micro par
  `endpoint_key`). La compilation vérifie que les
  champs listés couvrent chaque octet de l'en-tête et d'un slot : aucun champ ajouté n'échappe à
  l'empreinte. Une section de la même version disposée autrement, laissée par une compilation
  entre deux sorties, est traitée comme une section d'une autre version : l'APO la réinitialise
  au premier flux (`tests/section_laid_out_otherwise.rs`), l'overlay la refuse comme
  incompatible ; une section de la même disposition est gardée telle quelle
  (`tests/section_kept.rs`).
- **Plusieurs micros** : chaque micro équipé ouvert par une application a sa propre instance
  de l'APO dans audiodg, une par mode de traitement (une application en mode communication à
  côté d'une autre en mode par défaut) ; chaque instance prend un slot de lecteur de la même
  section. L'assistant accepte au plus `MAX_ENDPOINTS` micros (4), la moitié des slots
  (`MAX_READERS`, 8) : chacun peut recevoir la soundboard dans deux modes à la fois.
- **La copie de la voix propre** (le tap, lue par l'enregistreur et par la voix apprise) ne
  porte qu'un micro. L'APO lit le sien à `Initialize` (dernier périphérique de
  `pDeviceCollection`, l'endpoint) et le garde dans son slot (`endpoint`, clé
  `endpoint_key` de l'ID, insensible à la casse comme Windows) ; l'overlay écrit dans
  l'en-tête le micro qu'il veut (`tap_endpoint`, celui de `voice_mic` : le micro par défaut
  de Windows dès qu'une instance de l'APO le lit, avant même la réponse de l'assistant ou
  quand il échoue, sinon celui que l'assistant a nommé, voir `soundboard-engine.md`). Seules
  les instances
  de ce micro écrivent la copie, et l'une d'elles la prend aussitôt à une instance d'un autre
  micro, quel que soit l'ordre d'ouverture des applications. Tant que l'overlay n'en nomme
  aucun (0), la première instance vivante la garde, comme en v1. Un bloc de l'ancien micro
  déjà en cours d'écriture au moment du changement peut encore y finir.
- **Un anneau par lecteur**, au format de son flux (48 kHz, 44,1 kHz, 16 kHz…) : l'overlay
  rend le mixage une fois et le rééchantillonne pour chaque lecteur (« Remplissage du micro »
  dans [`soundboard-engine.md`](soundboard-engine.md)). L'APO lit son anneau et l'ajoute à la
  voix, sans filtre ni conversion dans le fil temps réel d'audiodg. La version 1 n'avait qu'un
  anneau, à la fréquence de son premier lecteur : un micro à une autre fréquence ne recevait
  rien. Une instance qui prend un slot n'est servie qu'une fois son format écrit, et rien de
  ce que l'overlay écrivait pour l'instance précédente ne lui parvient, même en pleine
  écriture. Elle commence deux anneaux devant l'ancienne position d'écriture : une instance
  précédente bloquée plus d'une seconde qui range sa position de lecture en retard la remet
  plus d'un anneau en arrière, et le lecteur saute alors au direct au lieu de rejouer
  l'anneau. Le battement d'un slot ne recule jamais : une instance bloquée depuis sa lecture
  de l'horloge ne fait pas paraître périmé le slot qu'une autre vient de prendre, qu'une
  troisième prendrait sinon.
- **Horloge et battements** : l'APO et l'overlay lisent la même horloge, celle des
  interruptions sans la veille ni l'hibernation (`QueryUnbiasedInterruptTime`) : au réveil,
  aucun battement n'a vieilli de la durée de la veille. Les tests de l'APO battent avec
  l'horloge de l'overlay (`lc_win_audio::now_ms`), et un test compare les deux horloges
  (unité et source), un autre compte les millisecondes de celle de l'overlay. Une instance
  qui juge un battement lit l'horloge après lui : un battement légitime n'est donc jamais en
  avance sur elle, quelle que soit la durée de son blocage. Un battement plus de dix secondes
  en avance
  (`BEAT_AHEAD_MS` ; le producteur et les diagnostics lisent l'horloge une fois par tour) est
  une valeur d'une section corrompue ou hostile : il ne garde ni le slot ni son tap, ni le
  producteur ni la voix qu'il coupe, et le battement suivant le ramène à l'horloge.
- **Prise d'un slot** : elle ne prend un slot que si personne ne l'a battu depuis qu'elle l'a
  jugé (échange atomique sur le battement), ne reprend jamais une prise en cours (son auteur,
  aussi longtemps bloqué soit-il, écrit encore le slot : bail, format, compteurs) et se
  termine par l'échange atomique de son propre bail. Une instance bloquée en pleine prise,
  même plusieurs minutes, n'écrit donc rien sur la prise d'une autre, ni fréquence ni canaux.
  Modèles loom (dont une prise bloquée d'une durée quelconque contre une prise fraîche à un
  autre format) et tests de `lc-mic-ring`.
- **Prise d'un audiodg mort** : le bail porte le processus qui prend le slot
  (`[pid:32][prise en cours:1][compteur:31]`). La section survit aux redémarrages du service
  audio et de l'overlay : une instance tuée en pleine prise (quelques microsecondes) laisserait
  son slot pris jusqu'au redémarrage du PC, et chaque mort de ce genre en bloquerait un de
  plus. Au `LockForProcess`, jamais sur le fil temps réel, l'APO libère donc les prises en
  cours dont le processus est mort de façon prouvée : `OpenProcess(SYNCHRONIZE |
  PROCESS_QUERY_LIMITED_INFORMATION)` puis une attente nulle signalée, ou aucun processus avec
  cet identifiant (erreur 87). Un processus vivant, le sien, ou un accès refusé garde la
  prise ; un identifiant réutilisé aussi, ce qui reste sûr. La libération est un échange
  atomique du bail exact vers 0 : une prise terminée, ou un slot pris de nouveau entre le
  constat et l'échange, reste tel quel. `LockForProcess` journalise `freed=N`.
- **Slots bloqués dans `overlay.log`** : pendant que des sons jouent, l'overlay surveille les
  slots et écrit une ligne quand leur état change : une prise en cours depuis plus d'une
  seconde (« prise de slot bloquée »), tous les slots pris (« un micro de plus ne reçoit pas
  la soundboard »), puis le retour à la normale.
- **Micro intact par défaut** : sans producteur vivant (battement de plus de 250 ms, ou de
  plus de dix secondes en avance), si le format n'est pas du float, si le slot ne peut pas
  être pris, ou si l'interrupteur `Disabled` est posé, le micro passe bit pour bit.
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
la fenêtre board) et attend son code de sortie. `status` tourne sans élévation, et son
attente est bornée (`run_bounded`) : passé 10 s (`STATUS_TIMEOUT`), ou dès que le fil de la
voix s'arrête, l'assistant est tué et l'état est lu comme un échec (`status_failed`). Un
assistant qui ne répond plus ne retient donc jamais l'arrêt de l'overlay. Sa sortie est lue à
côté de l'attente, pour qu'un état plus long que le tube ne le bloque pas.

| Commande | Effet |
|---|---|
| `install --endpoint <id> [--endpoint <id>…] --sid <SID>` | Pose l'APO sur exactement ces micros : copie la DLL dans `Program Files\LiveChat\MicApo\lc_mic_apo-v<ver>-<sha>.dll`, enregistre le CLSID, écrit chaque point de capture, remet dans leur état d'origine les micros équipés absents de la liste, redémarre le son une fois |
| `uninstall` | Remet tous les micros équipés (et ceux dont une sauvegarde reste) dans leur état d'origine, désenregistre, supprime la DLL et les dossiers |
| `repair` | `install` de nouveau, pour l'utilisateur enregistré, sur les micros équipés et ceux dont Windows a retiré l'APO |
| `status` | État en lignes `clé=valeur` (`lc_mic_setup::status`), dont une ligne `endpoint=` par micro qui porte l'APO, `unchecked=` par micro équipé où l'APO n'a jamais été vu tourner, `lost=` par micro dont Windows l'a retiré, `refused=` par micro sur lequel Windows n'applique pas d'effets et `refused_retry=` par micro refusé sans empreinte de pilote, à réessayer, `silent=` et `silent_again=` par micro équipé où le composant n'a pas démarré sans preuve qu'il se charge, une fois ou de nouveau ; code 0 si quelque chose de nôtre est sur le PC, 4 sinon |
| `disable` / `enable` | Interrupteur `Disabled` : l'APO laisse passer les micros |

Codes de sortie : `lc_mic_setup::cli::Exit` (0 OK, 2 usage, 3 non élevé, 4 rien d'installé,
5 point de capture invalide, 6 DLL absente, 7 registre, 8 fichiers, 9 services, 10 APO vu
sur aucun micro après l'installation).

### Ce que l'installation change

- **Point de capture** (`MMDevices\Audio\Capture\{guid}\FxProperties`) : le changement est
  calculé par une fonction pure (`plan.rs`) puis écrit. Notre CLSID est ajouté **en dernier**
  dans la liste MFX composite (`{d04e05a6-…},14`), après les effets du fabricant qui restent en
  place ; le mode par défaut est ajouté aux modes MFX ; « Améliorations audio » est réactivé.
  Sur un micro où la vérification a montré qu'il faut le GFX, notre CLSID va seul dans le GFX
  (`{d04e05a6-…},2`), jamais à la place de celui d'un fabricant. Les valeurs d'origine de
  chaque micro sont sauvegardées dans `HKLM\SOFTWARE\LiveChat\MicApo\Endpoints\{guid}\Backup`
  **avant** l'écriture (texte « lc-mic-setup backup 2 », qui garde aussi le GFX ; les
  sauvegardes « backup 1 » de l'overlay 3.36, sans GFX, restent lues).
- **Vérification** : chaque micro écrit par la commande, et chaque micro équipé où l'APO n'a
  jamais été vu tourner, est vérifié, **toujours après un redémarrage du son fait par cette
  commande**, après sa dernière écriture : s'il n'y a rien à écrire mais des micros à vérifier
  (un « Réparer » après un redémarrage raté, par exemple), le son redémarre d'abord. Sans cela,
  le moteur pourrait encore tourner sur les FxProperties d'avant, qu'il garde en cache, et un
  micro bien équipé serait jugé à tort. Chaque micro est ouvert (mode partagé, un fil par
  micro, 2 s au plus pour s'ouvrir) pendant que l'assistant lit la section de l'anneau. Un
  lecteur ne compte qu'**une seconde (`READER_TIMEOUT_MS`) après la première lecture de la
  section** : avant, l'emplacement d'un lecteur du moteur arrêté paraît encore vivant, et sa
  clé ne dit rien du moteur redémarré pour la vérification. Passé ce délai, le micro tourne
  dès qu'un lecteur porte sa clé (`endpoint_key`). Un micro ouvert 3 s entières (`WAIT_MS`)
  sans lecteur est **silencieux**, mais un silence ne vaut refus que si l'APO a prouvé qu'il
  se charge pendant ce passage :
  - **Témoins** : les micros équipés où l'APO a déjà été vu tourner, sous leur pilote actuel,
    sont ouverts aussi, à côté, sans être jugés ni attendus (seulement s'ils sont actifs) :
    leur lecteur montre que la DLL se charge dans le moteur redémarré. C'est ce qui permet de
    refuser un micro seul sans application dessus.
  - **Preuve** : un lecteur vivant de l'APO passé ce délai (celui d'un micro vérifié, d'un
    témoin ou du flux d'une application), au premier tour comme au second.
    Sans preuve (section absente, aucun lecteur nulle part), le silence ne vaut pas refus :
    voir « Muet » plus bas.
  - **Section pleine** (`MAX_READERS`, 8 lecteurs vivants) : l'APO de ce micro n'a peut-être
    pas trouvé de place ; un micro silencieux reste « non vérifié », jamais refusé. De même
    quand un lecteur ne nomme aucun micro (clé 0, une instance initialisée sans collection de
    périphériques).
  - **Échéance** : la vérification abandonne 6 s après son début (2 s pour ouvrir, 3 s
    d'attente, 1 s de marge) ; les fils qui tiennent les micros sont alors arrêtés et attendus
    2 s au plus. Un fil encore bloqué (dans l'ouverture ou dans son flux) est laissé derrière,
    son micro « non vérifié » : l'assistant se termine toujours, et ses fils avec lui.
  - Un micro qui ne s'ouvre pas, ou une section illisible, le laisse « non vérifié ».
  La décision est une fonction pure (`check.rs`, `Watch` et `run`, avec un faux PC qui ouvre,
  bloque ou se tait), testée sur tous les systèmes ; `win/check.rs` ne fait que l'alimenter.
  - **Il tourne** : marque `Checked` à côté de sa sauvegarde ; s'il tourne dans le GFX, ce choix
    est retenu (`MicApo\Slots\{guid}`) pour la prochaine fois qu'il sera coché. Les deux
    portent l'empreinte du pilote (`{83da6326-…},3` de ses propriétés) : si le pilote change,
    le micro redevient « non vérifié » et l'emplacement retenu est oublié.
  - **Silencieux dans la liste MFX, GFX libre** : dans la même commande, le micro est remis
    comme avant, notre CLSID va dans le GFX, le son redémarre une deuxième fois et le micro est
    vérifié de nouveau. Deux tours au plus : rien n'est déplacé au second, aucun état du
    registre ne fait redémarrer le son en boucle.
  - **Refusé dans les deux, ou GFX déjà pris par un fabricant** (avec preuve) : le micro est
    remis comme avant et refusé (`MicApo\Refused\{guid}`, avec l'empreinte de son pilote).
    Il n'est plus cochable tant que ce pilote reste le même ; un nouveau pilote efface le
    refus. Un refus sans empreinte (pilote qui n'en publie pas) ne dure pas : `status` le
    donne en `refused_retry=`, la case reste cochable avec l'étiquette du refus, et le micro
    est réessayé s'il est coché. Si ses améliorations étaient coupées avant l'installation,
    les recouper demande un redémarrage de plus : trois coupures au plus, un redémarrage
    avant la première vérification puis un au plus après chaque tour, pour tout ce que le
    tour a changé.
  - **Preuve au second tour seulement** : un micro silencieux au premier tour, qui n'a pas pu
    changer de place (GFX d'un fabricant), est refusé dès que le second tour prouve que l'APO
    se charge (un autre micro tourne dans le GFX, ou y est refusé, par exemple) ; la
    commande réussit. Il est remis comme avant dans le même redémarrage que ce second tour.
  - **Muet : aucune preuve dans les deux tours.** L'APO ne s'est chargé nulle part. Le micro
    passé au GFX pour rien est remis à sa place équipée d'origine (liste MFX, prise en compte
    au prochain redémarrage du son) et reste équipé et coché, mais **muet** : chaque silence
    est compté (`MicApo\Silent\{guid}`, `Tries` et l'empreinte du pilote ; effacé quand il
    tourne ou est refusé, oublié avec un nouveau pilote). `status` le donne en `silent=` la
    première fois, en `silent_again=` ensuite, à part des micros non vérifiés. `setup.log` dit
    « no reader of the APO anywhere … silent », et la commande sort en **10** (`NotLoaded`).
    « Suivre ma voix » ne le choisit pas, le son de test ne le compte pas, et la section le
    dit (« le composant n'y a pas démarré ») ; « Réparer » n'est proposé qu'une fois par
    empreinte de pilote (`silent`), jamais en boucle (`silent_again`).
  - **Non vérifié** (débranché, ouverture refusée) : il reste équipé et coché, avec l'étiquette
    « non vérifié ». S'il est branché, « Réparer » est proposé et la note le dit ; sinon il
    est vérifié au prochain « Appliquer » ou « Réparer » où il est branché. Les micros équipés
    par une version précédente, qui ne vérifiait rien, sont dans ce cas.
  - Composant désactivé : rien n'est vérifié (l'APO ne prend alors aucune place dans la
    section) ; la section ne propose pas « Réparer » pour un micro à vérifier et dit de
    réactiver d'abord le composant.
  - Un casque Bluetooth ouvert par la vérification passe en mains libres (son mono, qualité
    téléphone) le temps de ces quelques secondes. C'est aussi le cas d'un casque déjà
    vérifié : il est ouvert comme témoin à chaque « Appliquer » ou « Réparer » qui vérifie
    un autre micro.
  « Tout retirer », comme tout décocher puis « Appliquer » (c'est la même commande,
  `uninstall`), efface aussi les refus, les silences comptés et les emplacements retenus.
- **État lu sur les micros** : `status` parcourt tous les points de capture
  (`MMDevices\Audio\Capture`) et retient ceux dont la liste MFX composite ou le GFX nomme notre
  CLSID : ce qui tourne vraiment, avec ou sans fiche d'installation. Un micro qui porte l'APO sans
  sauvegarde (reste d'une version précédente) ne perd que notre CLSID au retrait. Un micro dont
  la sauvegarde reste mais qui ne porte plus le CLSID (le pilote a réécrit ses effets) est
  signalé `lost` : « Réparer » le rééquipe.
- **Désinstallation** : seules nos traces sont retirées. Notre CLSID est toujours enlevé ; le
  mode par défaut et la réactivation des améliorations ne sont annulés que si nous les avions
  ajoutés et que personne ne les a changés depuis. Les ajouts d'un tiers restent.
- **Réparation** : réinstaller garde les valeurs d'origine sauvegardées, sauf celles qu'un
  tiers (une mise à jour du pilote) a réécrites depuis l'installation : les siennes deviennent
  les valeurs d'origine, et la désinstallation les remet.
- **Clé d'installation** `HKLM\SOFTWARE\LiveChat\MicApo` : `UserSid`, `DllPath`, `ApoVersion`,
  `Disabled`, et les sous-clés `Endpoints` (sauvegardes et marques `Checked`), `Slots` et
  `Refused`. Pendant une commande élevée, `HKLM\SOFTWARE\LiveChat\MicApoProgress` dit où elle en
  est (`<début> applying|checking`) ; l'overlay la lit pour l'afficher, l'assistant l'efface en
  finissant. La fiche d'un seul micro des versions
  précédentes (`Endpoint` et `Backup` à la racine) est lue une fois comme la sauvegarde de son
  micro, et effacée dès que ce micro est réécrit ou remis.
- **Services** : tout changement (installation, micro ajouté ou retiré, retrait, nouvelle DLL,
  réparation, interrupteur) redémarre **Audiosrv seul**, une fois par commande quel que soit le
  nombre de micros (une fois de plus pour un micro passé au GFX ou remis après un refus, voir
  plus haut), puis relance les services dépendants qui tournaient. Une réinstallation identique
  ne redémarre rien. AudioEndpointBuilder n'est jamais redémarré. L'assistant pilote lui-même
  le gestionnaire de services (`win/services.rs`, plus de `net.exe`) : il arrête les dépendants
  qui tournaient (dans l'ordre que donne `EnumDependentServicesW`), puis Audiosrv, en regardant
  l'état toutes les 25 ms, 20 s au plus par service ; il relance Audiosrv **sur tous les
  chemins**, erreur comprise, puis les dépendants qui tournaient avant, et eux seuls. Chaque
  étape va dans `setup.log` avec son heure (« Audiosrv stopped at 156 ms »…). Un service qui ne
  s'arrête pas fait échouer la commande (« Le son de Windows n'a pas redémarré ») au lieu
  d'annoncer un redémarrage qui n'a pas eu lieu ; un Audiosrv qui ne repart pas aussi, avec
  toutes les étapes ; un dépendant qui ne repart pas est noté sans faire échouer. Un dépendant
  qui ne s'arrête pas fait échouer le redémarrage sans qu'Audiosrv soit arrêté, et les
  dépendants déjà arrêtés repartent. Risque qui reste : un assistant tué (fin de session,
  gestionnaire des tâches) entre l'arrêt d'Audiosrv et sa relance laisse le son coupé : aucun
  autre processus ne prend le relais. Le son revient en démarrant « Audio Windows » à la main
  (`services.msc`) ou en redémarrant le PC.
  **Coupure entendue : 0,5 s** (504 ms le 2026-12-11, son de test à −26 dBFS sur la sortie par
  défaut, relu en boucle locale), contre 2 938 ms avec `net stop /y` + `net start`, qui
  attendaient l'arrêt en sondant lentement. L'invite UAC coupe elle aussi le son environ
  0,44 s en s'affichant (bureau sécurisé), avant le redémarrage. La section de réglages
  annonce « une demi-seconde environ » avant chaque action.
- **Sécurité** : outils système appelés par chemin absolu, dossiers connus résolus par l'API
  (`SHGetKnownFolderPath`), ACL posées sur les dossiers (Administrateurs et SYSTEM en contrôle
  total, lecture pour les autres ; les droits qu'un utilisateur aurait laissés sur un dossier
  créé avant l'assistant sont retirés), point de réparation refusé, SID validé avant d'entrer dans
  la SDDL.

### Pourquoi Audiosrv seul

Les versions précédentes redémarraient AudioEndpointBuilder (`net stop AudioEndpointBuilder
/y`, qui arrête aussi Audiosrv) dès qu'un point de capture changeait : **17 s** de son coupé,
et des périphériques de lecture virtuels disparaissaient jusqu'à la relance de leurs
logiciels. Soundpad, lu sans rien changer (registre, services, journaux), pose son APO dans le
slot SFX et ne redémarre qu'Audiosrv. Une mesure sur un micro réel, faite avec un script élevé
hors du dépôt, a tranché :

| Essai | Résultat |
|---|---|
| FxProperties d'un micro que rien n'utilise écrites, sans redémarrage | L'APO ne se charge pas à l'ouverture suivante : Audiosrv garde les FxProperties en cache |
| Même écriture pendant qu'une application lit le micro | Pas chargé non plus |
| Audiosrv seul redémarré | **1 928 ms**, son dépendant relancé, aucun périphérique de lecture perdu ; l'APO se charge (mode par défaut, format float) |
| FxProperties remises, sans redémarrage | L'APO se charge encore |

Installer comme retirer demande donc un redémarrage, et Audiosrv seul suffit : une coupure
d'une demi-seconde environ par « Appliquer » depuis que l'assistant pilote les services
lui-même (voir « Services » plus haut), sans périphérique perdu.

## La section « Micro (soundboard) »

Dans **Paramètres**, après « Son » :

- **État**, une seule ligne : la phrase d'état, puis la liste des micros et « Appliquer ».
  - La phrase ne dit que ce qui ne va pas (aucun micro équipé, micros équipés débranchés ou
    désactivés dans Windows, composant retiré par Windows, réparation nécessaire, micro à
    vérifier, composant qui n'a pas démarré, désactivé, reste d'installation), sans nommer
    les micros équipés que la liste montre déjà ; quand tout va bien, elle est cachée.
    Elle ne change pas pendant une action, y compris quand elle dit ce qu'une vérification
    précédente a trouvé. Après une installation ou une réparation, elle dit ce que la
    vérification a trouvé (refus et micros non vérifiés, y compris ceux de nouveau cochés
    dans ce passage et toujours refusés ou non vérifiés), jusqu'à la prochaine case cochée,
    visite ou action réussie. Une action qui échoue n'a rien vérifié : la ligne garde ce
    qu'elle disait, sauf si l'échec rapporte un nouvel état dont la phrase dit autre chose ;
    cette phrase passe alors avant (décision du 2026-12-11).
  - L'avancement et le résultat d'une action s'affichent à droite du bouton cliqué :
    à côté d'« Appliquer », ou au bout de la ligne des boutons de « Composant » (choix de
    l'utilisateur, option C du 2026-12-11). Pendant l'action, avec un indicateur :
    « En attente de l'accord de Windows… » (l'overlay, juste avant l'invite),
    « Installation et redémarrage du son… » (ou « Retrait… », « Redémarrage du son… »),
    « Vérification des micros… » (l'assistant, via `MicApoProgress`, relayé par
    `overlay://mic-setup-progress`) ; puis ce que l'action a fait, ou pourquoi elle a
    échoué, jusqu'à la prochaine case cochée, action ou visite (Désactiver ou Réactiver
    réussi n'y dit rien : la phrase d'état dit déjà ce qu'il en est) ; un toast seulement si la
    page n'est plus affichée (avec ce que la vérification a trouvé). Le texte prend le reste
    de la ligne s'il y a la place (14 em), sinon la ligne sous les boutons, selon la place
    et jamais selon le texte ; sa hauteur de deux lignes est réservée dès le départ (un
    texte plus long serait coupé, entier dans son infobulle). Rien ne bouge pendant
    l'action ; à la fin, seul le nouvel état peut changer la page (la phrase « Désactivé : … »
    qui apparaît, « Réparer » qui disparaît).
  - Pendant l'action, les listes restent en place, leurs cases désactivées, avec l'état et
    les cases de départ, le volet ouvert ou replié comme il l'était, son bouton désactivé :
    un état relu entre-temps est illisible (l'assistant tient le registre, le son
    redémarre), et la page ne change ni de hauteur ni de forme. Les libellés des boutons ne
    changent pas. Seule la réponse de l'action remplace l'état affiché (sans réponse,
    l'état est relu).
- La liste, encadrée : un micro par ligne, une case à cocher (pas d'interrupteur), le nom
  suivi de ses étiquettes (« par défaut » en premier), à la ligne quand le nom est long.
  - En haut, toujours visibles, cochés : les micros équipés, y compris débranchés
    (« débranché »), désactivés dans Windows (« désactivé dans Windows ») ou dont Windows a
    retiré l'APO (« à réparer »). Un micro équipé jamais vu tourner porte « non vérifié » ;
    branché, il fait proposer « Réparer », que la phrase d'état nomme (composant désactivé :
    la ligne dit de le réactiver d'abord, sans « Réparer »). Un micro muet porte « le
    composant n'y a pas démarré » : « Réparer » est proposé la première fois, plus ensuite.
  - Dessous, le volet « Autres micros (n) » : les micros branchés non équipés. Il est replié
    par défaut ; ouvert ou replié à la main, il le reste jusqu'à la fin de la visite. Quand
    aucun micro n'est équipé, il n'y a pas de volet : tous les micros sont dans une seule
    liste, sans bouton pour la plier. Un micro refusé y est, sa case désactivée, avec
    « Windows n'applique pas d'effets à ce micro » ; il n'est jamais celui de la voix. Refusé
    sans empreinte de pilote, il garde la même étiquette mais sa case reste cochable, pour le
    réessayer.
  - Les deux listes suivent l'état appliqué, pas les cases : un micro coché dans le volet y
    reste, coché, et un micro décoché en haut y reste, décoché, jusqu'à « Appliquer ». La
    réponse de l'action recalcule les listes.
  Les cases partent de l'état du PC ;
  « Appliquer » s'active quand elles en diffèrent, ou sur un reste d'installation dès qu'une
  case est cochée (il réécrit la fiche d'installation), et fait tous les changements en une
  commande : une invite UAC, une coupure du son. Une fois `MAX_ENDPOINTS` cases cochées (4),
  les autres sont désactivées et la section l'indique (« 4 micros au plus. »). Tout décocher
  retire l'APO de tous les micros. Un micro dont Windows a retiré l'APO et qu'on décoche perd
  sa sauvegarde et n'est plus signalé. Les cases non appliquées sont oubliées en quittant la
  page.
- **Composant** : Réparer, Désactiver ou Réactiver, Tout retirer. Chaque action demande
  l'accord administrateur et redémarre le son.
- **Son de test** : un carillon de 0,7 s (−10 dBFS) écrit dans l'anneau de chaque lecteur, à
  sa fréquence, entendu par toute application qui lit un micro équipé. Si aucune application
  n'utilise de micro équipé, la section le dit ; le carillon s'arrête pour un micro qu'une
  application ferme pendant qu'il joue, pas pour les autres. Un seul son de test ou une seule
  action à la fois.

Le vu-mètre de « Suivre ma voix » (section « Soundboard », voir `soundboard-engine.md`)
écoute **un** des micros équipés, que le shell choisit (`voice_mic`, une seule fonction pure
dans `soundboard/mic_setup.rs`) et donne dans `voiceEndpoint` de `mic_setup_status` : le
micro par défaut de Windows s'il est équipé, branché et activé, sinon le premier micro
équipé, branché et activé dans l'ordre de Windows, sinon aucun (`mic_failed`) ; jamais un
micro refusé ni un micro muet, où l'APO ne tourne pas. C'est le
choix retenu par l'utilisateur, confirmé le 2026-12-10. La voix est apprise sur ce même micro (le fil de la voix demande
sa copie à l'APO, voir `soundboard-engine.md`), et le gain appris vaut pour tous les micros
équipés. La page
relit l'état quand Windows change les micros (`overlay://mic-devices-changed`, nouveau micro
par défaut compris) et quand la fenêtre revient au premier plan, tant qu'elle est affichée ;
si le micro choisi change, le vu-mètre repart sur le nouveau. Quand l'assistant échoue, le
vu-mètre ouvre le micro par défaut de Windows si une instance de l'APO le lit (`meter_mic`),
comme le fil de la voix ; sinon il dit que le composant manque, comme avant.

L'assistant est cherché dans le dossier `mic/` des ressources de l'installeur, puis à côté de
l'exécutable (build de développement : `cargo build -p lc-mic-setup -p lc-mic-apo` met les deux
dans `target/`). Sans assistant, la section l'indique et ne propose rien.

## Le bandeau de l'onglet Soundboard

L'onglet Soundboard d'une guilde lit l'état lui-même (`mic_setup_status`) et, quand les sons
ne partent dans aucun micro, affiche en haut un bandeau avec « Régler », qui ouvre Paramètres
sur la section « Micro (soundboard) » :

- aucun micro n'a le composant (rien d'installé, reste d'installation, ou tous les micros
  équipés retirés par Windows) ;
- le composant doit être réparé ;
- le composant est désactivé ;
- les micros équipés sont tous débranchés ou désactivés dans Windows ;
- le composant n'a démarré sur aucun des micros équipés branchés (micros muets).

Les sons restent jouables (le casque les entend). Le bandeau suit l'état que la section
change. Sur un autre système, ou sans assistant, il ne dit rien.

L'état est relu, une lecture à la fois et jamais à un simple rafraîchissement de l'onglet :

- à chaque affichage de l'onglet (autre onglet, autre guilde ou page Paramètres, puis retour) ;
- quand la fenêtre revient au premier plan pendant que l'onglet est affiché ;
- quand Windows change les micros pendant que l'onglet est affiché : l'overlay émet alors
  `overlay://mic-devices-changed` vers la fenêtre board.

Une relecture demandée pendant une lecture (Windows a pu changer les micros après son
départ) en relance une seule à la fin de celle-ci, quel que soit le nombre de demandes, si
l'onglet est encore affiché ou si la section des paramètres l'a demandée aussi. Une
lecture partie avant la réponse d'une action de la section (installation, réparation…) ne
remplace pas cette réponse, plus récente qu'elle.

Le suivi des changements (`lc_win_audio::CaptureWatch`) démarre avec la soundboard et
s'arrête à la sortie de l'overlay. Il tourne sur un fil à lui, dans l'appartement COM
multithread :

- un `IMMNotificationClient`, enregistré auprès de l'énumérateur de périphériques, reçoit
  l'ajout, le retrait et le changement d'état (branché, débranché, activé, désactivé) des
  points de capture, les changements de leurs propriétés d'effets (`PKEY_FX_*`,
  `PKEY_CompositeFX_*`, modes de traitement), et le changement du micro par défaut (rôle
  console, celui que la liste marque ; le micro écouté par le vu-mètre peut en dépendre).
  Ses rappels arrivent sur un fil de Windows : ils lisent seulement le préfixe de l'ID
  (`{0.0.1.` pour la capture, les sorties sont ignorées) ou le flux et le rôle, puis posent
  un drapeau et un événement, sans allouer ni bloquer ;
- la clé `MMDevices\Audio\Capture` est surveillée dans le registre
  (`RegNotifyChangeKeyValue`, sous-arbre), et le fil compare l'empreinte des `FxProperties`
  de tous les points de capture après chaque écriture (noms des points, puis nom, type et
  données de chaque valeur ; une clé `FxProperties` vide compte comme absente). Une mise à
  jour de pilote réécrit ces valeurs depuis son INF, directement dans le registre, sans
  passer par l'API audio : aucune notification de `IMMNotificationClient` ne garantit de la
  signaler, alors que cette surveillance la voit (le test réécrit les valeurs dans le
  registre, sans API audio, et l'événement part). Les autres écritures sous la clé
  (propriétés, état) ne changent pas l'empreinte et ne disent rien ;
- sans clé de capture (aucun micro encore, ou clé supprimée), le client écoute quand même, et
  la clé est rouverte au prochain changement que Windows signale ;
- une rafale de changements (un micro branché en donne plusieurs, un pilote réécrit ses
  valeurs une à une) donne un seul événement, une seconde après le dernier changement, au
  plus quatre secondes après le premier ;
- à l'arrêt, le client est désenregistré, et aussi si le fil se termine sur une erreur.
  L'énumérateur ne garde aucune référence sur le client (un client relâché sans
  désenregistrement est libéré, constaté en test) : le fil le garde vivant tant qu'il est
  enregistré.

L'overlay n'attend jamais le service audio. Le suivi démarre aussitôt et le client
s'enregistre sur son fil : s'il ne le peut pas, l'overlay le note dans `overlay.log`
(« changements des micros non suivis ») dès que le fil le sait, et l'onglet se contente des
relectures à l'affichage et au retour au premier plan. L'arrêt attend le fil deux secondes
au plus : un fil coincé dans un appel que le service ne rend pas est laissé derrière, et
l'overlay le note (« suivi des micros mal arrêté »).

Ce que le suivi ne voit pas : l'enregistrement du composant (CLSID, DLL) et la liste des micros
équipés que tient l'assistant. Seuls l'assistant, lancé par la section (sa réponse remplace
l'état affiché), et la désinstallation de l'overlay (`installer-hooks.nsh`) les écrivent ; une
DLL supprimée à la main n'apparaît qu'au prochain affichage de l'onglet ou au prochain retour
de la fenêtre au premier plan.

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
    le micro bit pour bit, `Initialize` ne lit que les octets reçus (page de garde), un APO
    libéré rend son slot, une instance initialisée comme le GFX (`APOInitSystemEffects2`)
    nomme son micro dans son lecteur, et deux flux à 48 kHz et 16 kHz mélangent chacun ce qui
    a été fait pour eux ;
  - ceux de l'assistant (`apps/lc-mic-setup/src/win/`) exécutent le vrai code du registre et
    les commandes de bout en bout, sans élévation, sur une HKLM redirigée vers une clé jetable
    de HKCU (`RegOverridePredefKey`, `win/fake.rs`) : installer sur plusieurs micros en un seul
    redémarrage, réinstaller, changer de DLL, retirer un micro de la liste, déplacer, retirer,
    reste d'installation sans fiche, fiche d'un seul micro des versions précédentes, micro
    retiré par Windows, réparer, désactiver, état, échecs à chaque étape, et la vérification :
    micro refusé dans la liste MFX qui tourne dans le GFX (deux redémarrages, emplacement
    retenu), refusé partout ou GFX d'un fabricant (remis, refusé tant que le pilote ne change
    pas), non vérifié puis vérifié, micro d'une version précédente revérifié, silence sans
    preuve jamais refusé (remis dans la liste MFX, muet, code 10), « Réparer » d'un micro
    muet proposé une fois puis plus, témoins ouverts et preuve d'un témoin, preuve du
    second tour qui refuse les silences du premier, redémarrage avant toute
    vérification (le `System` enregistré refuse une vérification avant un redémarrage de la
    commande), vérification et emplacement liés au pilote, refus sans empreinte réessayé. Fichiers,
    services, journal, avancement et vérification passent par le trait `System`, enregistré
    dans les tests (`win/tests.rs`, où un micro peut refuser un emplacement seulement) ; les
    fonctions de fichiers tournent dans un dossier temporaire. Le redémarrage des services
    (`win/services.rs`) tourne sur un gestionnaire simulé, au temps compté en regards : ordre
    d'arrêt et de relance, jamais AudioEndpointBuilder, le délai de 20 s tenu au regard près,
    un Audiosrv qui s'arrête en retard, qui ne s'arrête pas, qui ne repart pas, un dépendant
    qui ne s'arrête pas ou ne repart pas, une liste de dépendants illisible ; la lecture des
    états et des codes d'erreur du gestionnaire est faite de fonctions pures, testées seules ;
    un test lit le vrai gestionnaire du PC, sans rien changer et sans supposer que le PC a du
    son. La décision de la vérification (`Watch` et `run`, `tests/check.rs`) a ses propres
    tests et propriétés, dont un faux PC où un micro s'ouvre en retard, jamais, ou bloque son
    fil, un lecteur périmé du moteur d'avant et un témoin qui tourne ; les tests des bornes
    échouent au lieu de bloquer quand une borne disparaît.
    Seule l'option `REG_OPTION_BACKUP_RESTORE`, qui demande les privilèges d'un assistant
    élevé, est remplacée par l'option simple dans les tests. Les dossiers du journal sont
    créés pour de bon dans un dossier temporaire : sur le runner, élevé, le test vérifie leur
    propriétaire et leurs droits exacts ; sans élévation, que le refus du changement de
    propriétaire est signalé avant tout changement de droits. Un second test, donnant le
    dossier à l'utilisateur courant, vérifie partout que les droits plantés avant l'assistant
    disparaissent ;
  - ceux de `lc-win-audio` ouvrent une section `Local\` (`LocalSection`), vérifient qu'elle
    vit jusqu'à son dernier handle, que l'overlay y voit chaque anneau où la disposition le
    met, comparent la liste des micros (actifs, désactivés, débranchés) avec les comptes de
    Windows, appellent directement le client de notification (micros notés, sorties, ID
    courts et propriétés autres que les effets ignorés), regroupent une rafale de changements
    en un seul, enregistrent le client auprès du vrai énumérateur puis vérifient qu'il ne l'est
    plus après l'arrêt (Windows répond alors `E_NOTFOUND` à un second désenregistrement, la
    réponse documentée depuis Windows Vista et Windows Server 2008 ; toute autre réponse fait
    échouer le test), remplacent le service audio par un service lent, qui refuse ou qui
    panique (le suivi démarre sans l'attendre, le refus arrive à `on_failure`, l'arrêt rend la
    main au bout de deux secondes et remonte la fin refusée ou la panique), vérifient que
    chaque événement et chaque clé fermés ne désignent plus leur objet (`CompareObjectHandles`
    sur une copie du handle, insensible aux handles des autres tests), et
    surveillent une copie volatile de la clé de capture sous `HKCU` : une
    réécriture des `FxProperties` est signalée une fois, les autres écritures jamais, et une
    clé absente au départ, ou supprimée puis refaite, est suivie dès le changement suivant que
    Windows signale,
    comparent le découpage de la ligne de commande avec celui de Windows, et lancent des
    programmes par `ShellExecuteExW` (le verbe `open` à la place de `runas`) en
    vérifiant qu'aucune fenêtre d'erreur n'apparaît ;
  - ceux de l'overlay jouent le son de test dans une `LocalSection` lue comme audiodg la lit
    (jamais dans le vrai micro), par un lecteur puis par deux à 48 et 16 kHz à la fois, et
    lisent l'état avec un assistant simulé.
- `overlay-tauri` : construit le composant, l'embarque, vérifie après installation que
  l'assistant tourne sur un Windows propre (`status` → 4) et que le dossier `mic/` disparaît à
  la désinstallation. Le job **tests JS de l'overlay** couvre la section et le bandeau
  (`mic-setup.test.mjs`, `mic-settings-selection.test.mjs`, `mic-settings-run.test.mjs`,
  `soundboard-mic-banner.test.mjs`).
- En local, `cargo xtask verify` tourne dans Coder (Linux) ; son étape clippy lancée sur le PC
  Windows est le job **clippy (windows)**.

## Matrice manuelle

Ce que les tests ne peuvent pas exécuter : l'invite UAC, les privilèges de sauvegarde et de
restauration (le propriétaire Administrateurs posé par `icacls` n'est vérifié que par la CI,
dont le runner est élevé), le vrai redémarrage d'Audiosrv et le chargement de l'APO par
audiodg sur un micro réel. À refaire à la main sur un vrai PC à chaque changement de l'APO ou
de l'assistant (elle demande l'accord administrateur et redémarre le son) :

| Essai | Attendu |
|---|---|
| Ouvrir « Autres micros », cocher un micro matériel, Appliquer | Une invite UAC, son coupé une demi-seconde environ, aucun périphérique de lecture perdu ; pendant l'action rien ne bouge (le micro coché reste dans le volet, ouvert, tout désactivé), à droite d'« Appliquer » l'attente de l'accord, l'installation, la vérification ; puis « Les micros cochés reçoivent la soundboard. » au même endroit et le micro passe en haut |
| Aucun micro équipé, ouvrir les Paramètres | Tous les micros dans une seule liste, sans volet ni bouton pour la plier ; après un Appliquer réussi, le micro est en haut et le volet « Autres micros » replié |
| Un seul micro équipé, aucune application dessus, Réparer | Les autres micros équipés vus tourner sont ouverts comme témoins (`setup.log`) ; s'il n'y en a aucun et que rien ne prouve que l'APO se charge : « le composant n'y a pas démarré », « Réparer » proposé une fois ; un second Réparer muet ne le propose plus |
| Composant désactivé, micro « non vérifié » | Pas de « Réparer » : la phrase d'état dit de réactiver d'abord le composant |
| Micro refusé sans empreinte de pilote (case cochable), le recocher, Appliquer | La phrase d'état, au-dessus de la liste, dit que Windows n'applique pas d'effets à ce micro ; à droite d'« Appliquer », « Les micros cochés reçoivent la soundboard. » |
| Cocher Steam Streaming Microphone (ou un autre micro dont le pilote n'a pas de modes de traitement), Appliquer | Une invite, deux coupures ; le micro passe au GFX et le carillon s'y entend ; `setup.log` : « trying the post-mix effect » puis « the APO runs (gfx) » |
| Micro sur lequel Windows n'applique aucun effet (ni MFX ni GFX) coché, Appliquer | Remis comme avant (FxProperties identiques au relevé d'avant), case non cochable, « Windows n'applique pas d'effets à ce micro » ; décocher puis recocher les autres ne le propose pas ; mise à jour de son pilote → de nouveau cochable |
| Même essai, `apo.log` ouvert | `Initialize size=88` (`APOInitSystemEffects2`) pour l'instance du GFX, et le carillon s'entend : Windows passe bien au GFX la collection de périphériques qui nomme le micro (le test `a_post_mix_instance_names_its_microphone_in_its_reader` ne vérifie que la lecture de l'APO) |
| Micro vérifié, puis mise à jour ou réinstallation de son pilote (empreinte `{83da6326-…},3` changée) | « non vérifié » de nouveau et « Réparer » proposé ; un emplacement GFX retenu est oublié ; Réparer le revérifie |
| Casque Bluetooth coché, Appliquer, musique en cours dans le casque | Le casque passe en mains libres quelques secondes pendant la vérification, puis la musique revient en stéréo |
| Micro équipé débranché, Appliquer sur un autre, puis le rebrancher et Appliquer | « non vérifié » la première fois, plus rien la seconde |
| Cocher deux micros, Appliquer | Une seule invite et une seule coupure ; le carillon s'entend dans les deux |
| Deux applications sur deux micros équipés, l'un à 48 kHz, l'autre à 16 kHz (casque Bluetooth en mains libres) | Un son entier dans les deux, à la bonne hauteur, sans trou |
| Overlay mis à jour, composant de la version précédente installé | État « Une réparation est nécessaire », bandeau « Le composant micro doit être réparé », son de test indisponible ; Réparer rend la soundboard |
| Décocher un des deux, Appliquer | Il reste en haut, décoché, jusqu'à la réponse ; puis il passe dans le volet et retrouve ses valeurs d'origine, l'autre garde la soundboard |
| Son de test, Discord ouvert sur un micro équipé | Le carillon s'entend dans le test micro de Discord |
| Son de test, aucune application sur un micro équipé | Message « Aucune application n'utilise le micro » |
| Débrancher le seul micro équipé | Case « débranché », bandeau de l'onglet Soundboard |
| Débrancher puis rebrancher le micro équipé, onglet Soundboard affiché, fenêtre au premier plan | Le bandeau paraît puis disparaît en une à deux secondes, sans changer d'onglet |
| Deux micros équipés, Paramètres affichés en « Suivre ma voix », changer le micro par défaut de Windows de l'un à l'autre | Le vu-mètre repart en une à deux secondes et mesure la voix dans le nouveau micro par défaut |
| Deux micros équipés, Discord ouvert d'abord sur celui qui n'est pas le micro par défaut, puis le micro par défaut ouvert, parler | `overlay.log` nomme le micro par défaut (« micro de la voix ») ; la barre de la voix suit le micro par défaut, pas celui de Discord |
| Overlay tué pendant un son | Le micro repasse tel quel en moins de 300 ms |
| Désactiver puis Réactiver | Micro intact, puis soundboard de nouveau entendue |
| Tout retirer | FxProperties identiques au relevé d'avant l'installation ; DLL et clés supprimées |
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
