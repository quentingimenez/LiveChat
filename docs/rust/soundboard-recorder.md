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
| `crates/lc-win-audio` (`loopback.rs`, `sessions.rs`) | Les appels Windows : capture par processus (`VAD\Process_Loopback`), sessions audio des sorties actives, liste des processus, chemin d'un exécutable |
| `apps/lc-overlay/src/recorder/` | Les réglages `recorder`, les fils de capture (Windows), le contrôle du quota, les fichiers FLAC, le replay qui attend le board, les commandes `recorder_*` |
| `web/app/core/recorder.js`, `web/app/views/recorder-settings.js`, `web/app/views/recorder-replay.js` | La section « Enregistreur de replay » de Paramètres, et l'ouverture d'un replay dans l'éditeur |

## Les pistes

| Piste | Source |
|---|---|
| A1 | Le micro propre, avant la soundboard : lu dans la copie (« tap ») que l'APO du micro écrit dans la section partagée |
| A2 | Le mix de la soundboard |
| A3 à A8 | Une application par piste : la capture du processus qui a une session audio et de ses enfants |

- Le micro (A1) n'existe que pendant qu'une application l'ouvre, avec le composant micro de
  LiveChat installé : sans application, l'APO ne tourne pas et ne remplit pas la copie.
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
- pour le micro, l'heure de lecture de la copie moins la durée du bloc.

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
  son de l'utilisateur), un paquet marqué silencieux, la liste des processus. Ces tests ne
  tournent que sous Windows.
- Overlay : réglages, quota, fichiers, commandes, et la lecture de la copie du micro sur une
  section en mémoire écrite par le vrai chemin de l'APO (`recorder::sources`).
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
| Discord en vocal, parler, sauver | A1 « Micro » (voix sans soundboard), une piste « Discord » |
| Sans application sur le micro | Pas de piste A1 ; la section le dit |
| Un média du board joué pendant l'enregistrement | Aucune piste pour l'overlay ni pour WebView2 |
| Sept applications qui jouent tour à tour | La plus anciennement muette perd sa piste, sans rien y laisser |
| Fermer une application qui joue, la relancer et la refaire jouer | Elle est de nouveau capturée, sur sa piste |
| Sauver en plein jeu (board fermé) | Aucun focus volé ; le replay s'ouvre à l'ouverture du board |
| Éteindre l'enregistreur | « Arrêté », mémoire à 0, plus aucune capture |

### Alignement d'un clic (< 10 ms)

But : vérifier que les pistes restent alignées entre elles, sans gigue ni dérive.

1. Installer un câble audio virtuel et le choisir comme micro de Discord. Discord garde le micro
   ouvert, donc l'APO tourne.
2. Dans un lecteur, jouer un fichier de clics (un clic net par seconde) **sur le câble** : le
   lecteur a sa piste (A3), et le micro entend les mêmes clics par le câble (A1).
3. Enregistreur à 30 s. Sauver après 40 s, trois fois de suite.
4. Dans l'éditeur, mesurer pour chaque clic l'écart entre A3 et A1 : position du front de A1
   moins celle de A3.

Attendu : dans un replay et d'un replay à l'autre, l'écart varie de moins de 10 ms (pas de
gigue, pas de dérive sur 30 s). Sa valeur moyenne est la latence du câble et du micro, que
l'enregistreur ne compense pas : la noter.

### Mémoire à 120 s

1. Enregistreur à 120 s, le micro ouvert par une application, sept applications qui jouent
   (navigateur, lecteurs…).
2. Après trois minutes, relever « en mémoire » dans la section et la mémoire privée de
   l'overlay dans le Gestionnaire des tâches.
3. Éteindre l'enregistreur, relever de nouveau.

Attendu : au plus 164,8 Mo annoncés, une mémoire de l'overlay qui monte d'autant au plus et
cesse de monter, puis qui redescend une fois l'enregistreur éteint.
