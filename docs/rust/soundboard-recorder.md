# Enregistreur de replay (P8)

L'overlay garde en mémoire les dernières secondes de ce que l'utilisateur entend et dit, une
piste par source. « Sauver le replay » ouvre ces pistes dans l'éditeur de montage (P7) : on
coupe, on règle les volumes, puis on ajoute le résultat au board.

L'enregistreur est **éteint par défaut**. Rien n'est capturé avant que l'utilisateur l'active
dans Paramètres. Rien n'est écrit sur le disque ni envoyé tant qu'il ne sauve pas.

## Les pièces

| Pièce | Rôle |
|---|---|
| `crates/lc-recorder` | La partie pure, pour tous les OS : pistes (`LaneAllocator`), timeline circulaire (`TimelineRing`), placement des blocs (`Placer`), horloge, rééchantillonnage, choix des processus à capturer, détection des pistes muettes, encodage FLAC |
| `crates/lc-win-audio` (`loopback.rs`, `sessions.rs`, `devices.rs`) | Les appels Windows : capture par processus (`VAD\Process_Loopback`) et capture d'un micro, sessions audio des sorties actives et d'un micro, liste des processus, chemin d'un exécutable, micro par défaut |
| `apps/lc-overlay/src/recorder/` | Les réglages `recorder`, les fils de capture (Windows), le contrôle du quota, les fichiers FLAC, le replay qui attend le board, les commandes `recorder_*` |
| `web/app/core/recorder.js`, `web/app/views/recorder-settings.js`, `web/app/views/recorder-replay.js` | La section « Enregistreur de replay » de Paramètres, et l'ouverture d'un replay dans l'éditeur |

## Les pistes

| Piste | Source |
|---|---|
| A1 | Le micro par défaut de Windows, ouvert tant que l'enregistreur tourne ; quand il est équipé du composant micro de LiveChat, lu dans la copie (« tap ») que son APO écrit dans la section partagée : la voix avant la soundboard |
| A2 | Le mix de la soundboard |
| A3 à A8 | Une application par piste : la capture du processus qui a une session audio et de ses enfants |

- Le micro (A1) est le micro par défaut de Windows (rôle « console »), ouvert en continu tant
  que l'enregistreur tourne, qu'une application l'utilise ou non : Windows montre donc LiveChat
  parmi les applications qui utilisent le micro. Il est revérifié chaque seconde : un autre
  micro par défaut, ou le composant posé ou retiré, fait repartir A1 seule. Une capture refusée
  (micro pris en exclusif, accès au micro refusé dans la confidentialité de Windows) ou arrêtée
  (micro débranché, service audio redémarré par l'installation du composant) est rouverte après
  2 s.
- La copie ne porte qu'un micro : celui que la soundboard suit (`tap_endpoint` de la section),
  le micro par défaut quand il est équipé (voir `soundboard-mic.md`). A1 est lu dans la copie
  quand elle porte le micro par défaut, relu à chaque lecture de la copie : une copie d'un autre
  micro, ou qui n'en nomme aucun (micro par défaut sans le composant), n'est jamais lue, et A1
  prend alors le micro par défaut tel que Windows le donne. La soundboard nomme le micro par
  défaut équipé dès qu'une instance de l'APO le lit, avant même la réponse de l'assistant,
  quand il échoue, et dans la seconde quand Windows passe à un autre micro équipé : A1 est sur
  la copie dès son premier regard quand une application tenait
  déjà le micro. Quand A1 l'ouvre la première, la copie le nomme juste après : la même capture
  continue, seuls ses paquets cessent d'alimenter A1, qui repart une fois (aucune
  réouverture).
- Quand A1 est lu dans la copie, la capture de LiveChat sert d'abord à faire tourner l'APO :
  la voix sans les sons de la soundboard, déjà sur A2. Si la copie reste immobile 2 s
  (composant désactivé, améliorations audio coupées sur ce micro, section inaccessible), l'APO
  ne tourne pas et n'ajoute donc rien : A1 prend les paquets de la capture, jusqu'à ce que la
  copie bouge de nouveau. Les 2 s dépassent le délai (`READER_TIMEOUT_MS`, 1 s) au bout duquel
  un APO qui tourne reprend la copie d'un flux arrêté ; une assertion à la compilation le garde.
- Un autre micro est enregistré tel que Windows le donne : un mixeur (Voicemeeter…) qui y mêle
  la soundboard la met aussi sur A1.
- Garder le micro ouvert en continu a les effets d'une application qui le garde ouvert : un
  casque Bluetooth dont le micro est celui par défaut passe en mode « mains libres » (son de
  sortie dégradé) tant que l'enregistreur tourne, et Windows peut ne pas se mettre en veille
  tout seul. C'est le choix produit : l'enregistreur s'éteint dans la section.
- Le son de test du composant (Paramètres du micro) ne compte pas les flux de l'overlay lui-même
  (l'enregistreur, le vu-mètre) : sans autre application sur les micros où son APO tourne (le
  micro de chaque lecteur vivant de la section), il répond qu'aucune application ne les utilise
  (`capture_sessions`, sessions actives des autres processus).
- Une application ne prend une piste qu'au premier son qu'elle joue. Les processus d'un même
  exécutable partagent une piste.
- Au-delà de six applications, celle qui est muette depuis le plus longtemps cède sa piste,
  mais seulement quand son dernier son est sorti du replay (la durée gardée plus une seconde) :
  la piste est vidée en changeant de main, sans rien perdre qu'une sauvegarde pourrait prendre.
  Avant, la nouvelle application n'a pas de piste et son son n'est pas gardé. Sept applications
  qui jouent ensemble ne se volent donc jamais leurs pistes à tour de rôle.
- L'arbre de processus de l'overlay n'est jamais capturé : les médias du board ne sont pas une
  application de l'utilisateur.

Chaque bloc porte l'heure du compteur de performance à laquelle il a été capturé :
- pour une application, l'heure du paquet donnée par WASAPI ; un paquet dont WASAPI dit
  l'heure fausse suit le précédent, et après un paquet perdu (discontinuité) la source repart
  sur l'heure du suivant ;
- pour la soundboard, l'heure du premier échantillon de chaque bloc de 10 ms que le moteur
  copie dans sa prise (`soundboard::mix_tap`). Au repos, le moteur n'écrit rien : un bloc qui
  arrive plus loin que la tolérance du placement (5 ms) après le précédent suit un silence, ou
  des blocs perdus par la prise, et repart sur sa propre heure. Tant que la soundboard n'a pas
  de moteur, l'enregistreur lui redemande une prise toutes les 2 s ; il en redemande une aussi
  quand le moteur lâche la sienne ;
- pour le micro lu dans la copie, l'heure de lecture moins la durée du bloc ; pour un micro
  enregistré directement, l'heure du paquet donnée par WASAPI, avec les mêmes règles que pour
  une application.

Le placement garde chaque source continue et suit ses heures par une erreur lissée, ce qui
absorbe la gigue et la dérive des horloges. Après des échantillons perdus, un changement de
fréquence ou une section rouverte, la source repart sur sa propre heure.

## La sauvegarde

On sauve depuis la section de Paramètres ou par le raccourci global « Sauver le replay »
(`shortcuts.soundboardSaveReplay`, au niveau des actions de la soundboard : il n'existe pas en
mode invité). Un raccourci qui ne peut pas sauver (enregistreur éteint ou indisponible, rien
entendu, échec d'encodage) le dit au board par `overlay://recorder-save-failed` (`{ code }`),
affiché en toast.

1. Le replay s'arrête 100 ms avant le clic : les derniers paquets de chaque source sont arrivés.
2. Chaque piste qui a du son devient un fichier FLAC 48 kHz 16 bits (mono pour le micro,
   stéréo sinon), nommé `A3-Discord.flac`. Les pistes muettes sont écartées.
3. Un replay tient toujours dans un montage (8 pistes au plus pour 50 sources, 120 s pour
   3 600 s) : le code le vérifie à la compilation.
4. L'overlay annonce le replay au board (`overlay://recorder-replay`). Le board l'ouvre dans
   l'éditeur dès qu'il est affiché avec une guilde active, sans éditeur ni fenêtre ouverts
   par-dessus : une sauvegarde en plein jeu ne prend pas le focus. Seul le dernier replay
   attend. Si la guilde active ne permet pas d'ajouter un média, le board le dit une fois et
   le replay attend une guilde qui le permet.
5. Les fichiers passent par l'envoi habituel du montage (`openMontageFromFiles`, une piste par
   fichier, nommée par sa source).

Le serveur garde ses propres limites : 50 sources par guilde au plus, 6 h de vie, une taille
plafonnée. Le client ne connaît ni le nombre de sources déjà envoyées par la guilde ni la
taille maximale : au-delà, le serveur refuse l'envoi (`429 montage_sources_full`).

## Mémoire

Huit pistes au plus, en 16 bits à 48 kHz : le micro en mono, sept pistes en stéréo. La
section indique le plafond pour la durée choisie : 164,8 Mo à 120 s, 41,2 Mo à 30 s. Changer
la durée relance l'enregistreur et vide ce qui était gardé. L'éteindre libère tout, y compris
le replay qui attendait le board ; une sauvegarde encore en cours à ce moment n'est pas gardée.

## Tests

- `lc-recorder` : tests unitaires et propriétés (`cargo test -p lc-recorder`).
- `lc-win-audio` : la capture d'un processus muet (le processus de test lui-même, jamais un
  son de l'utilisateur), un paquet marqué silencieux, la liste des processus, le format
  demandé à un micro, le refus d'un micro inexistant, une capture vue en marche tant que son fil
  tourne (un fil de remplacement, sans périphérique audio), le micro par défaut lu sans
  l'ouvrir et comparé à la liste des micros actifs, et les sessions d'un micro listées sans
  l'ouvrir. Aucun test n'ouvre un vrai micro. Ces tests ne tournent que sous Windows.
- Overlay : réglages, quota, fichiers, commandes, la source de A1 (micro par défaut, ou copie
  quand elle le porte), sa tenue (`MicHolder`, avec de fausses captures : micro tenu, changé,
  refusé, arrêté, copie immobile puis de nouveau active ; micro par défaut relu chaque seconde,
  micro de la copie à chaque lecture ; même micro lu autrement sans réouverture), le placement des paquets d'un micro, la lecture de la
  copie du micro sur une section en mémoire écrite par le vrai chemin de l'APO (`CopyReader` :
  section cherchée de nouveau toutes les deux secondes, lue depuis son échantillon le plus récent),
  et A1 qui ne garde que le micro par défaut quand deux micros équipés sont ouverts
  (`recorder::sources`) ; la copie qui porte le micro par défaut équipé avant la réponse de
  l'assistant ou après son échec, lue par A1 dès son premier regard, puis un nouveau micro par
  défaut équipé dans la seconde sans réponse de l'assistant (`soundboard::voice`) ;
  le son de test refusé quand seul l'overlay tient le micro, et entendu
  quand une autre application utilise l'un des micros équipés (`soundboard::mic_setup`,
  Windows).
- JS : `apps/lc-overlay/dev/tests/recorder.test.mjs`.
- Board simulé : `dev/board-mock.html?settings&recorder`, puis `__mock.saveReplay()` dans la
  console, ouvre un faux replay de trois pistes dans l'éditeur ; `__mock.pressSaveReplay()` simule le
  raccourci.

## Matrice manuelle

Ce que les tests ne peuvent pas faire : écouter de vraies applications et un vrai micro. Aucun
test automatique ne capture le son de l'utilisateur. À refaire à la main à chaque changement
des fils de capture (`recorder/capture.rs`) ou de `lc-win-audio` :

| Essai | Attendu |
|---|---|
| Activer, jouer une vidéo dans le navigateur, sauver | Une piste au nom du navigateur ; l'éditeur s'ouvre quand le board est affiché |
| Discord en vocal, parler, sauver | A1 « Micro » avec la voix, une piste « Discord » |
| Parler sans aucune application sur le micro, sauver | A1 « Micro » avec la voix ; Windows montre LiveChat sur le micro |
| Micro par défaut = celui du composant, jouer un son de la soundboard en parlant | A1 : la voix seule ; A2 : le son |
| Composant sur deux micros, le micro par défaut et un autre ouvert par Discord, parler dans chacun | A1 : la voix du micro par défaut seulement |
| Assistant absent (dossier `mic/` renommé), micro par défaut équipé ouvert par Discord, jouer un son de la soundboard en parlant | A1 : la voix seule ; le vu-mètre montre la voix |
| Composant sur deux micros ouverts par Discord, changer le micro par défaut de Windows de l'un à l'autre en jouant un son de la soundboard | A1 : la voix seule du nouveau micro, au plus une seconde de l'ancien |
| Micro par défaut = celui du composant, composant désactivé (Paramètres du micro), parler | A1 « Micro » avec la voix, après 2 s |
| Redémarrer le service audio (Réparer le composant) pendant l'enregistrement | A1 repart quelques secondes après |
| Son de test du composant, enregistreur allumé, aucune autre application sur le micro | « Aucune application n'utilise le micro » |
| Changer le micro par défaut de Windows pendant l'enregistrement | A1 suit le nouveau en une seconde environ ; les autres pistes continuent |
| Un média du board joué pendant l'enregistrement | Aucune piste pour l'overlay ni pour WebView2 |
| Sept applications qui jouent tour à tour | La plus anciennement muette perd sa piste, sans rien y laisser |
| Fermer une application qui joue, la relancer et la refaire jouer | Elle est de nouveau capturée, sur sa piste |
| Sauver en plein jeu (board fermé) | Aucun focus volé ; le replay s'ouvre à l'ouverture du board |
| Éteindre l'enregistreur | « Arrêté », mémoire à 0, plus aucune capture |

### Alignement d'un clic (< 10 ms)

But : vérifier que les pistes restent alignées entre elles, sans gigue ni dérive.

1. Installer un câble audio virtuel et en faire le micro par défaut de Windows.
2. Dans un lecteur, jouer un fichier de clics (un clic net par seconde) **sur le câble** : le
   lecteur a sa piste (A3), et le micro entend les mêmes clics par le câble (A1).
3. Enregistreur à 30 s. Sauver après 40 s, trois fois de suite.
4. Dans l'éditeur, mesurer pour chaque clic l'écart entre A3 et A1 : position du front de A1
   moins celle de A3.

Attendu : dans un replay et d'un replay à l'autre, l'écart varie de moins de 10 ms (pas de
gigue, pas de dérive sur 30 s). Sa valeur moyenne est la latence du câble et du micro, que
l'enregistreur ne compense pas : la noter.

### Mémoire à 120 s

1. Enregistreur à 120 s, sept applications qui jouent (navigateur, lecteurs…).
2. Après trois minutes, relever « en mémoire » dans la section et la mémoire privée de
   l'overlay dans le Gestionnaire des tâches.
3. Éteindre l'enregistreur, relever de nouveau.

Attendu : au plus 164,8 Mo annoncés, une mémoire de l'overlay qui monte d'autant au plus et
cesse de monter, puis qui redescend une fois l'enregistreur éteint.
