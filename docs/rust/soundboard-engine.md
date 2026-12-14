# Moteur audio de la soundboard (P4)

L'overlay joue les sons de la soundboard de la guilde active **dans le micro de l'utilisateur**
(par l'anneau de l'APO, voir [`soundboard-mic.md`](soundboard-mic.md)) et, s'il le veut, **dans
son casque**. Ce document décrit ce que la P4 livre : la caisse `lc-audio`, les nouveaux modules
de `lc-win-audio`, la synchro, la lecture des sons en flux et la boucle de mélange de l'overlay,
la section de réglages « Soundboard », et l'interface que les phases suivantes utilisent
(raccourcis P5, onglet P6, enregistreur P8).

## Les pièces

| Pièce | Rôle |
|---|---|
| `crates/lc-audio` | Tout le moteur sans OS ni `unsafe` (`forbid(unsafe_code)`), testé sous Linux : décodage (en flux ou entier), anneau d'alimentation d'un son (`feed`), mixeur, remplissage de l'anneau, dérive du casque, sélection, push-to-talk, prise pour l'enregistreur, cœur `engine::Core` |
| `crates/lc-win-audio` | Les appels Windows du moteur : `render.rs` (flux WASAPI partagé du casque, `RenderStream`), `devices.rs` (`render_devices`, liste des sorties), `input.rs` (`SendInput` par scan code), `keys.rs` (table `KeyboardEvent.code` → scan code, compilée partout), `clock.rs` (QPC, `MmcssScope`, timer haute résolution) |
| `apps/lc-overlay/src/soundboard/sync.rs` | Lecture de `GET /overlay/soundboard`, comparaison de deux instantanés, ordre de lecture, raccourcis de la soundboard |
| `apps/lc-overlay/src/soundboard/sounds.rs` | Les sons tels que l'appareil les voit (`ready`, `pending`, `failed`), l'URL que chacun lit, leur volume mesuré, les arrêts ; aucun fichier. Suppression de l'ancien dossier de cache |
| `apps/lc-overlay/src/soundboard/stream.rs` | Un son lu pendant qu'il arrive : `HttpSource` (lecture HTTP au fil de l'eau), `play` (décodage dans l'anneau, remise au moteur) |
| `apps/lc-overlay/src/soundboard/engine.rs` | Le fil de mélange : `Io` (la couche OS), `WinIo` sous Windows, `NullIo` ailleurs et dans les tests |
| `apps/lc-overlay/src/soundboard/devices.rs` | Quand ouvrir l'anneau de l'APO et le casque (`Opened`, derrière le trait `Devices`) : la règle se teste sans OS, `WinDevices` n'est que les appels |
| `apps/lc-overlay/src/soundboard/mod.rs` | État partagé, interface du contrat (`dispatch`, `bindings`, `mix_tap`), synchro, événements |
| `config.rs` (`SoundboardSettings`), `settings.rs` | Section `soundboard` des réglages de l'appareil |
| `web/app/core/sound-engine.js`, `web/app/views/sound-engine-settings.js` | Section « Soundboard » de la page Paramètres |

L'overlay ne contient toujours pas d'`unsafe` hors de `win32.rs` : l'`unsafe` audio et clavier
est dans `lc-win-audio`.

## `lc-audio`

Tout tourne en `f32` stéréo entrelacé à 48 kHz (`lc_audio::RATE`, `CHANNELS`).

- **Décodage** (`decode.rs`) : symphonia (MP3, AAC dans MP4 ou en ADTS, piste son d'une vidéo
  MP4), puis rubato vers 48 kHz. Mono copié des deux côtés, plus de deux canaux réduits à gauche
  et droite avec le centre à −3 dB. Deux façons de lire un fichier :
  - **en flux** (`decode_stream`, ce que joue la soundboard) : le fichier est lu au fur et à
    mesure, chaque bloc décodé est rééchantillonné à 48 kHz stéréo de façon incrémentale et
    remis à un `sink` qui répond `Flow::More` ou `Flow::Stop` (arrêt immédiat). Seul le bloc
    en cours est tenu : un fichier de n'importe quelle longueur prend la même mémoire, sans
    limite de durée. Les blocs mis bout à bout sont ceux que donne `decode_bytes` pour le même
    fichier ;
  - **entier** (`decode_bytes`, `Clip` : sons courts et tests) : borné à `MAX_CLIP_SECONDS`
    (10 min, `Clip::truncated`).

  Un paquet illisible est sauté, un flux coupé garde ce qui précède, un fichier dont rien ne se
  décode est refusé. Échantillons non finis remis à zéro.
- **Alimentation d'un son** (`feed.rs`, `feed(capacity_frames)` → `FeedWriter` / `FeedReader`) :
  l'anneau par lequel passe un son lu en flux, un écrivain (le fil de décodage) et un lecteur
  (le fil de mélange), en atomiques, sans verrou ni allocation après sa création. Sa taille est
  fixe : l'écrivain attend de la place (`free_frames`) au lieu de grandir. L'écrivain dit quand
  le son est entier (`finish`, ou en étant lâché : le son finit après ce qu'il a écrit) ; un
  lecteur lâché (son arrêté, coupé ou oublié) est vu par l'écrivain (`is_abandoned`), qui arrête
  le téléchargement. Un anneau à sec avant la fin (`Next::Wait`) est un réseau en retard, pas la
  fin : le son reprend quand les trames reviennent.
- **Mixeur** (`mixer.rs`) : mode **couper** (un nouveau son arrête les autres) ou **superposer**
  (au plus 16 voix, la plus ancienne part en premier). Un son relancé recommence. Arrêt, coupure,
  pause et reprise passent par un fondu de 5 ms (`FADE_FRAMES`) ; un son démarre tel quel. Gain
  par son jusqu'à 200 %, sortie toujours finie et dans `[-1, 1]`. Les fondus se calculent sur des
  compteurs de trames : le mixage ne dépend pas du découpage des rendus. Une voix joue un
  `Sound` : `Sound::Clip` (tenu entier) ou `Sound::Feed` (lu dans un anneau `feed`, avec la
  durée annoncée par le serveur, 0 si inconnue) ; un `Feed` à sec est muet jusqu'au retour des
  trames, et ses trames sont libérées à mesure qu'elles sont jouées. `Mixer::replay` ne rejoue
  qu'un `Clip` : un `Feed` est relancé par l'overlay, qui le récupère à nouveau.
- **Remplissage du micro** (`fill.rs`, `FillController`) : un par lecteur de l'APO (un micro
  équipé dans un mode de traitement), qui garde l'anneau de ce lecteur environ 30 ms en avance
  (marge qui grandit après un manque, 120 ms au plus, et repart de 30 ms pour un nouveau
  lecteur). C'est **l'horloge du micro qui donne le rythme** : on écrit ce que l'APO a consommé.
  Le mixage est rendu une fois, à la demande du lecteur le plus gourmand, et rééchantillonné
  vers la fréquence de chaque lecteur (`MicResampler`) : tous reçoivent le même son. Un lecteur
  en retard (horloge plus lente, flux qui ne lit plus) garde au plus `MAX_BACKLOG_MS` (240 ms)
  de mixage en attente, le plus ancien part au-delà ; la fin d'un son attend le plus lent
  (`MIC_LINGER_MS` plus l'écart entre les files).
- **Casque** (`drift.rs`, `stream.rs`) : le casque a sa propre horloge. Le mixage rendu pour le
  micro alimente aussi un tampon du casque, rééchantillonné vers le format de la sortie ; le
  `DriftController` corrige le rapport de rééchantillonnage (±0,2 % au plus) pour que ce tampon ne
  se vide ni ne grossisse. Le tampon est amorcé à 30 ms (`MONITOR_LEAD_MS`) plus ce que la sortie
  prend d'un coup : le son arrive un peu plus tard dans le casque, puis n'attend plus. Un trou
  (micro qui cesse de lire) se signale une fois (`monitor_underrun`) et le tampon n'est réamorcé
  qu'au retour du son du micro ; quand le lecteur de l'APO expire (1 s), le casque redonne le
  rythme. Une sortie bloquée garde au plus 500 ms de son (`MONITOR_MAX_MS`), le plus ancien part.
  Sans micro, le casque demande ses trames et la fin d'un son est vidée jusqu'à sa dernière trame ;
  avec le micro, elle sort en pas entiers, suivie des 40 ms de silence que le moteur envoie encore
  au micro (`MIC_LINGER_MS`). La correction en cours se lit par `Core::monitor_correction()`.
  Le micro de l'APO est mono : le mixage y part en `(G + D) / 2`.
- **Sélection** (`select.rs`) : aléatoire **sans répétition** par portée (toute la soundboard ou
  une catégorie) — chaque son passe une fois avant qu'un autre repasse, et un nouveau tirage ne
  commence jamais par le dernier son du précédent ; suivant et précédent parcourent l'ordre de la
  soundboard à partir du dernier son joué, en bouclant.
- **Push-to-talk** (`ptt.rs`, `PttMachine`) : la touche descend au début d'un son et remonte
  après le délai de relâche quand le dernier son a fini de partir dans le micro ; un son lancé
  pendant le délai la garde enfoncée sans second appui. Une touche **que l'utilisateur tient
  déjà** au début d'un son est la sienne : ni appuyée ni relâchée par le moteur.
- **Cœur** (`engine.rs`, `Core`) : un `tick(now)` par réveil du fil de mélange. Qui donne le
  rythme, dans l'ordre : le micro (une application le lit à travers l'APO), sinon le casque,
  sinon l'horloge murale pour que les sons avancent et finissent quand même. `is_busy(now)`,
  demandé juste après le tick au même instant, dit s'il reste quelque chose à faire (un son
  audible, la fin d'un son encore en route vers le micro ou le casque, la touche tenue) ; ce tick
  a déjà dit à l'APO que le son est fini, aucun producteur ne reste donc marqué « en lecture »
  sur un anneau vide.

## Le fil de mélange de l'overlay

`engine::run` tourne dans un fil à lui, sous MMCSS (« Pro Audio ») avec un timer haute
résolution, et reçoit ses ordres par un canal (`Command`). La couche OS est derrière le trait
`Io` : `WinIo` (section partagée de l'APO par `MicLink`, flux WASAPI du casque, `SendInput`,
horloge d'interruption non biaisée, QPC) sous Windows, `NullIo` (horloge murale, rien d'ouvert) ailleurs et dans
les tests.

- **Au repos** (aucun son) : attente d'un ordre jusqu'à 500 ms, section de l'APO fermée. Le
  casque reste ouvert 30 s après le dernier son (pas de délai d'ouverture au suivant) puis se
  ferme. Au son suivant, la section est rouverte ; si aucune application n'a le micro ouvert, elle
  n'existe pas : le son ne passe que dans le casque, nouvel essai au plus une fois par seconde
  (seulement après un échec : un son lancé juste après un autre retrouve l'anneau tout de
  suite).
- **En lecture** : un tick toutes les 2 ms. Les changements de lecture sont publiés tout de suite,
  les positions au plus 10 fois par seconde (`PUBLISH_EVERY_MS`).
- **Sortie du casque** perdue (débranchée) : rouverte, au plus un essai par seconde ; une sortie
  choisie qui n'existe plus retombe sur la sortie par défaut. Choisir une autre sortie rouvre le
  casque dessus tout de suite, même juste après un échec.
- **Son de test du micro** (`mic_test_sound`) : tant qu'il joue, le moteur laisse l'anneau au
  carillon (`mic_setup::test_sound_active`) et ne joue que dans le casque.
- **Arrêt** (fermeture de l'overlay) : voix rétablie, producteur marqué arrêté, touche relâchée,
  puis réponse ; l'overlay attend au plus 500 ms.
- **Overlay tué** : plus de battement ; l'APO repasse le micro tel quel après
  `PRODUCER_TIMEOUT_MS` (250 ms, `lc-mic-ring`).

## Synchro et lecture en flux

- **Synchro** : `GET /overlay/soundboard` de la guilde active, au démarrage, au changement de
  guilde active, à la reconnexion ou au changement du board de cette guilde, et sur
  `soundboard.changed` (bras de `net/ws.rs`). Une seule à la fois (`SyncGate`) : une demande
  arrivée pendant une synchro en relance une après. 401, 403 et 404 vident la soundboard ; une
  autre erreur garde l'instantané s'il est de la même guilde.
- **Comparaison** : deux instantanés sont « la même soundboard » au-delà des URL signées (qui
  changent à chaque réponse). Seule une synchro qui change la soundboard appelle
  `crate::shortcuts::reapply_for_session(app)` et émet `overlay://soundboard-changed`. Après un
  `soundboard.changed` du serveur pour la guilde active, l'événement est relayé **une fois la
  synchro faite** (même si rien n'a changé) ; pour une autre guilde, il est relayé tout de suite.
  Les sons retirés sont oubliés par le moteur (arrêtés s'ils jouent).
- **Ordre de lecture** (suivant, précédent) : les catégories dans leur ordre avec leurs sons, puis
  les sons sans catégorie.
- **Rien n'est stocké** : la synchro ne télécharge aucun son. Elle garde seulement, par son, son
  `assetId`, l'URL signée à lire et l'état montré au board (`sounds.rs`, `Sounds::track`). Un
  son n'est récupéré qu'au moment où il est joué, et rien n'en reste après : ni fichier sur le
  disque, ni échantillons en mémoire.
- **États des sons** (`ItemState`, `soundboard_cache_get` et `overlay://soundboard-cache`) :
  `ready` (jouable), `pending` (le serveur convertit encore le média, `processing`) ou `failed`
  (import en échec côté serveur, fichier que cette version ne sait pas décoder, ou pas de
  fichier du tout : un direct, un item sans asset). Un fichier illisible n'est marqué `failed`
  qu'après une lecture qui échoue au décodage, pour la session ; le son retente sa chance s'il
  quitte la soundboard puis y revient. Une erreur réseau ou HTTP ne change pas l'état.
- **Ce qu'un son lit** : `audioUrl` quand le serveur la donne (pour une vidéo, la piste son seule
  en ADTS, extraite par ffmpeg sans réencodage et envoyée au fur et à mesure : l'image n'est
  jamais téléchargée), sinon `mediaUrl` (serveur plus ancien).
- **Une lecture** (appui sur un raccourci, clic sur le board, aperçu) : un fil
  `soundboard-stream` à lui, lancé sans bloquer l'appelant :
  1. **Signature** : si l'URL expire dans moins de 60 s (`RESIGN_MARGIN_MS`,
     d'après `mediaUrlExpiresAt`), une synchro la signe à nouveau avant l'ouverture (attente
     d'au plus `RESIGN_WAIT`) ; un 401 ou un 403 à l'ouverture (`FetchError::Expired`) fait la
     même chose **une fois**, puis l'URL re-signée est ouverte. Un second refus n'est pas
     retenté.
  2. **Lecture HTTP au fil de l'eau** (`stream::HttpSource`, client partagé `shared_client`
     pour garder la connexion ouverte d'une lecture à l'autre) : seul le tampon de la réponse
     est tenu. Quand le serveur annonce `Accept-Ranges: bytes` et une longueur, une connexion
     coupée reprend à l'octet où elle s'est arrêtée par une requête `Range` (au plus
     `MAX_REOPENS` reprises par son), et un saut demandé par le décodeur aussi ; un petit saut
     en avant (`SKIP_BYTES`) lit et jette les octets sur la même connexion. Un serveur qui
     répond `200` à une requête `Range` est refusé plutôt que relu depuis le début. Délai de
     20 s par lecture (`READ_TIMEOUT`, appliqué à chaque lecture, pas au son entier). Sans
     `Range` (la piste son d'une vidéo, envoyée au fur et à mesure en `200`), une coupure finit
     le son là où il en est.
  3. **Décodage bloc par bloc** (`lc_audio::decode::decode_stream`) dans un anneau `feed` d'une
     seconde (`FEED_FRAMES`, 384 Ko) ; le décodage attend que le moteur fasse de la place.
  4. **Remise au moteur** (`Command::Play` ou `Command::Preview` avec un `Sound::Feed`) dès
     que 100 ms sont prêtes (`START_FRAMES`) ; un son plus court part à la fin de son
     décodage. Ce qui a été décodé avant une coupure du flux est joué. Un arrêt arrivé entre la
     demande et la remise l'emporte (voir `soundboard_stop` plus bas).
  5. **Fin** : le son est décodé jusqu'au bout, ou le moteur l'a lâché (arrêt, coupure par un
     autre son en mode couper, son oublié par la synchro, fermeture de l'overlay) : le fil le
     voit (`is_abandoned`) et coupe le téléchargement. Le moteur lit l'anneau ; à sec, il joue
     du silence jusqu'au retour des trames.
- **Mémoire** : aucun son au repos ; environ 384 Ko par son en cours de lecture, quelle que soit
  sa longueur.
- **Rejouer** (`Replay`) relance le dernier son joué (pas un aperçu) en le récupérant à
  nouveau ; rien sans son joué auparavant. **Aléatoire, suivant et précédent** ne choisissent
  que des sons `ready`.
- **Jouer un son qui n'est pas `ready`** : erreur `not_cached` (le nom reste celui du contrat ;
  le board le grise grâce à `overlay://soundboard-cache`).
- **Ancien cache** : les versions précédentes téléchargeaient chaque son dans
  `%LOCALAPPDATA%\<identifiant de l'app>\soundboard-cache` (à côté de la configuration d'une
  instance isolée) ; ce dossier est supprimé au démarrage (`sounds::remove_leftover_cache`, qui
  ne supprime qu'un dossier nommé `soundboard-cache`).

## Volume des sons dans le micro

Le serveur normalise déjà chaque son (−18 LUFS) : un seul gain du micro suffit pour tous, pas de
réglage par son. Ce gain se choisit de deux façons (`soundboard.micMode`).

### Le gain (`soundboard/engine.rs`, `mic_gain_db`)

- **Suivre ma voix** (`"voice"`, défaut) : `gain = voix − référence des sons + écart`, en dB, au
  plus +12 dB (`MAX_MIC_GAIN_DB`, le maximum de l'APO). L'écart (`micOffsetDb`) va de −20 à
  +12 dB, 0 par défaut. Tant que la voix est inconnue (`voiceLufs` à `null`), le gain est 0 dB.
- **Référence des sons** (`sound_reference`) : la médiane du volume dans le micro (le mélange
  mono que reçoit l'APO) des sons de la synchro en cours, un par fichier ; −21 LUFS
  (`SOUND_MIC_LUFS`) tant qu'aucun n'est mesuré. Ce volume se mesure pendant la lecture
  (`lc_audio::loudness::SoundLoudness`, même valeur que `mic_loudness` sur le son entier), et
  n'est retenu que pour un son joué en entier (pas arrêté ni refusé) ; seuls ces nombres sont
  gardés, jamais les échantillons, et un son qui quitte la soundboard emporte le sien. Le moteur
  n'est reconfiguré que quand la référence bouge d'au moins 0,5 dB (`REFERENCE_STEP_DB`).
- **Fixe** (`"fixed"`) : le gain est le réglage (`micGainDb`), de −40 à +12 dB par pas de 1 dB,
  ou `null` pour muet ; la voix est ignorée.
- Le casque garde son propre gain (`monitorGainDb`), de −40 à +6 dB ou `null` pour muet.
- En dernier recours, `lc-audio` borne encore le gain du micro à ×4 (+12 dB, `bounded_mic`) et
  celui du casque à ×2 (+6 dB) : un réglage hors bornes ne passe jamais à l'APO.

### La voix apprise (`soundboard/voice.rs`, `lc_audio::loudness`)

- Un fil de l'overlay lit toutes les 100 ms la copie de la voix propre que l'APO écrit
  (`read_tap`, à côté de l'enregistreur, sans rien lui prendre), **seulement quand la section
  de l'APO existe**, c'est-à-dire quand une application a déjà ouvert le micro. Il n'ouvre
  jamais le micro.
- **Un seul micro est appris : celui du vu-mètre** (`voice_mic`, voir `soundboard-mic.md`). Le
  fil écrit sa clé (`endpoint_key` de son ID) dans l'en-tête de la section
  (`set_tap_endpoint`, à chaque lecture) : seules les instances de l'APO de ce micro écrivent
  la copie, et l'une d'elles la prend aussitôt à une instance d'un autre micro, même ouvert
  avant par une autre application. Le fil relit le micro choisi (l'assistant, lent) à son
  premier passage, après chaque changement des micros signalé par Windows, après chaque
  `mic_setup_run`, et 30 s après une lecture ratée (`MicFollow`). Un changement de micro
  repart sur un nouveau flux (ce que l'ancien micro venait d'écrire n'est pas lu) ; ce qui a
  été appris reste.
- **Le micro par défaut de Windows l'emporte tant qu'une instance de l'APO le lit**
  (`VoiceChoice`, `equipped_default`, `live_readers`, sans battre à la place du
  producteur) : le composant est alors sur ce micro, et « Suivre ma voix » le suit. Cela vaut
  avant la première réponse de l'assistant, quand il échoue (absent, état illisible) et quand
  le micro par défaut change avant sa réponse suivante : le fil relit le micro par défaut
  chaque seconde, et aussitôt après chaque réponse ou échec de l'assistant. La clé est écrite
  avant la lecture de l'assistant, qui peut être lente : l'enregistreur lit le micro par défaut
  dans la copie dès son premier regard, sans bascule, et suit un nouveau micro par défaut
  équipé dans la seconde, sans attendre l'assistant (sinon A1 entendrait l'ancien micro brut,
  avec les sons de la soundboard, jusqu'à sa réponse). Hors de ce cas, le micro que
  l'assistant a nommé : le même micro ne relance rien (ni flux ni apprentissage), un autre fait
  repartir le flux ; aucun avant sa première réponse ni après un échec.
- Sans micro choisi (aucun micro équipé branché et activé, ou l'assistant muet et aucune
  instance de l'APO sur le micro par défaut), rien n'est appris ni affiché, et la copie revient
  à la première instance venue.
- Volume selon BS.1770 : filtre K, blocs de 400 ms (pas de 100 ms), porte absolue −70 LUFS et
  porte relative −10 LU (silences et bruit de fond écartés), sur une fenêtre glissante des
  180 dernières secondes de parole. L'estimation n'est publiée qu'après 20 s de parole cumulée.
- **Porte de parole** (`NoiseFloor`), avant les deux portes BS.1770 : un bloc est de la parole
  s'il dépasse de plus de 10 dB le bruit de fond du micro (donc au moins −60 LUFS, au-dessus
  de la porte absolue). Le bruit de fond est le 3ᵉ bloc le plus calme des 10 dernières
  secondes, borné à `−70..=−50` LUFS : un clic ou une coupure de 200 ms ne le bouge pas, une
  pause de 0,7 s dans 10 s de parole suffit à le lire. Il descend aussitôt et monte d'au plus
  1 dB/s. Grâce à la borne de −50, une voix plus forte que −40 LUFS reste de la parole même
  sans presque aucune pause.
- **Une phrase n'est retenue qu'une fois suivie d'une pause.** Les blocs de parole d'une
  phrase attendent, jugés contre le bruit de fond du début de la phrase ; un bloc qui n'est
  pas de la parole (une pause) les fait entrer dans la fenêtre. Une suite de plus de 15 s sans
  pause est jetée en entier : c'est un bruit stable (ventilateur, climatisation, jeu), même
  s'il démarre après un moment calme, ou une voix qui ne s'arrête jamais. Un micro ouvert où
  personne ne parle (la page des réglages lue en silence, un push-to-talk au repos) n'apprend
  donc rien, et une parole rare (5 %) n'est pas tirée vers le bruit. Un trou dans le flux
  (`set_rate`) jette la phrase qu'il coupe, et sa suite jusqu'à la prochaine pause : un bruit
  stable n'y gagne pas 15 s de plus ; un son du board qui joue au milieu d'une phrase ne la
  coupe pas.
- **D'une phrase, seuls les blocs voisés sont appris** (`lc_audio::voicing`, d'après YIN) : une
  voix qui parle ou chante répète la même impulsion glottique toutes les 2,5 à 14 ms (400 à
  70 Hz), un bruit ne se répète pas, quel que soit son niveau. Le son est filtré à 60–1000 Hz,
  analysé à environ 4 kHz, et toutes les 10 ms les 29 dernières ms sont comparées à elles-mêmes
  décalées de 0,25 à 14 ms (différence moyenne normalisée cumulée de YIN) : la trame est voisée
  quand un décalage de la plage de hauteur laisse moins de 0,2 de la différence moyenne des
  décalages plus courts. Un bloc est voisé quand au moins 6 de ses 40 trames le sont (60 ms sur
  400 : une voyelle courte, qu'un bloc de parole contient presque toujours, et qu'un bloc où
  le bord d'une phrase n'occupe qu'un quart contient encore). Mesuré sur une minute : bruit
  blanc, rose et clics de clavier jamais sous 0,3, bruit brun sous 0,2 sur 0,02 % des trames
  seulement, voyelles d'une voix synthétique (70 à 400 Hz, souffle et bruit 10 dB plus bas
  compris) le plus souvent sous 0,1. Le voisement ne fait que trier ce qu'une phrase apprend :
  les blocs non voisés l'allongent toujours (la limite de 15 s compte tous ses blocs) et seule
  une pause au sens du niveau la finit, si bien que rien n'est appris qui ne l'était pas avant.
  Coût : de l'ordre d'un million d'opérations par seconde de son, sans allocation après la
  création.
- Conséquences : un bruit dont le niveau fluctue (±3 à ±5 dB d'un bloc à l'autre : télé qui
  souffle, rue, ventilation irrégulière) et un clavier tapé par rafales ne sont plus jamais
  appris, même quand ils dépassent de 10 dB le fond (−38 ±3 LUFS ou −52 à −44 LUFS pendant une
  minute : rien) ; une voix entendue 10 % du temps par-dessus un tel bruit est apprise à son
  propre volume (−25 LUFS lu à 1 dB près, là où le seul seuil d'énergie lisait −33). Un
  chuchotement n'a pas de hauteur : il n'est pas appris (choix : c'est du souffle, qui ne dit
  rien du volume de la voix).
- Limites :
  - un bruit plus fort que −40 LUFS ne laisse jamais une phrase finir, rien n'est appris
    par-dessus (le mode « Fixe » reste là pour ça) ;
  - un son périodique qui fluctue et dépasse de 10 dB le fond est pris pour la voix : la voix
    ou la musique d'une télé, un moteur. Le détecteur reconnaît une voix, pas celle de
    l'utilisateur ;
  - une voix plus grave que 70 Hz (une fin de phrase en voix craquée) n'est pas voisée, et
    les blocs d'une phrase faits seulement de consonnes sourdes (« ss », « ch ») ne sont pas
    appris : l'estimation est celle des parties voisées de la parole.
- Les blocs où un son du board est audible dans le micro (sa fin comprise) ou où un aperçu
  joue dans le casque sont sautés : la fuite du son vers le micro n'est pas prise pour la voix.
  Ils font quand même tourner les filtres.
- Enregistrement dans `soundboard.voiceLufs` (arrondi au dixième) : la première estimation tout
  de suite, puis quand elle a bougé d'au moins 0,5 dB et au plus une fois par minute, et à
  l'arrêt de l'overlay si elle diffère encore. Chaque enregistrement recalcule le gain ; la
  valeur sert dès le démarrage suivant.
- Seul ce chiffre est gardé : aucun échantillon ne survit au bloc de 400 ms mesuré, rien
  n'est écrit sur disque.

### Le micro n'est ouvert que par le vu-mètre

- Rien d'autre que le vu-mètre n'ouvre le micro : l'apprentissage de la voix et le moteur ne
  font que lire ou écrire la section qu'une application a déjà ouverte.
- Le vu-mètre ne tourne que tant que la page des paramètres est affichée et visible ; il
  ouvre le micro si aucune application ne l'a (pour que l'APO tourne) et jette ce qu'il lit.
  Avec plusieurs micros équipés, il ouvre celui que le shell choisit (`voiceEndpoint` de
  `mic_setup_status`, voir `soundboard-mic.md`) : le micro par défaut de Windows s'il est
  équipé, sinon le premier équipé, branché et activé. Ce choix changé (Windows, un micro
  débranché…), la page relance le vu-mètre sur le nouveau micro.
- Il s'arrête en quittant la page, et côté overlay dès que son **bail de 2 s** n'est plus
  renouvelé (page fermée, cachée ou plantée). Tableau caché dans la zone de notification ou
  réduit : le prochain `soundboard_levels_get` l'arrête et referme le micro, sans attendre la
  page. Tableau revenu (focus ou page de nouveau visible) : la page relance le vu-mètre, qui
  rouvre le micro. Détails dans les commandes, plus bas.
- Un flux perdu pendant que le vu-mètre tourne (service audio redémarré par un changement du
  composant micro, micro réinitialisé : `AUDCLNT_E_DEVICE_INVALIDATED`,
  `AUDCLNT_E_SERVICE_NOT_RUNNING`…) se referme et se rouvre après une attente de 0,5 s,
  doublée à chaque ouverture ratée jusqu'à 8 s : jamais de boucle rapide. Un flux perdu avant
  d'avoir tenu 8 s (`STEADY_MS`) compte comme une ouverture ratée : un micro qui se perd dès
  qu'il s'ouvre est réessayé de plus en plus rarement, pas toutes les 0,5 s ; un flux qui a
  tenu fait repartir l'attente de 0,5 s. Un flux qui ne donne plus aucun paquet pendant plus
  d'1 s (`QUIET_LIMIT_MS`, alors qu'un flux qui tourne en donne un toutes les 10 ms environ,
  silence compris) est perdu de la même façon : un micro qui cale sans erreur ne laisse pas
  l'APO à l'arrêt jusqu'à la fin du bail. Avant son premier paquet, un flux ouvert a 4 s
  (`FIRST_PACKET_GRACE_MS`) : un casque Bluetooth met d'abord en place sa liaison mains libres,
  ce qui peut dépasser la seconde, et refermer le flux pendant ce temps couperait la liaison,
  qui recommencerait sans jamais tenir. Une autre erreur
  laisse le flux ouvert, sauf si elle revient à chaque vidage pendant 1 s. Un changement du
  composant réussi (`mic_setup_run`) relance aussi le vu-mètre depuis la page, même quand le
  micro suivi reste le même.

### Les aperçus

« ▶ Jouer » dans les réglages lance un **aperçu** (`soundboard_preview`) :

- il atteint le casque, au volume du casque, même si « Écouter dans le casque » est coupé ;
- la barre « Soundboard » du vu-mètre montre son niveau tel qu'il serait dans le micro ;
- il n'atteint jamais l'anneau du micro ni la prise de l'enregistreur (`mix_tap`), n'appuie
  jamais sur le push-to-talk et ne coupe jamais la voix.

## Interface pour les autres phases

### Rust (`apps/lc-overlay/src/soundboard/mod.rs`)

Conforme au contrat :

```rust
pub enum SoundboardAction { Play { item_id }, Stop, PauseToggle, Replay,
                            Random { category_id: Option<String> }, Next, Previous }
pub fn dispatch(app: &AppHandle<Wry>, action: SoundboardAction);      // ne bloque jamais
pub struct SoundboardBinding { pub accelerator: String, pub action: SoundboardAction,
                               pub label: String }
pub fn bindings(app: &AppHandle<Wry>) -> Vec<SoundboardBinding>;
pub fn mix_tap(app: &AppHandle<Wry>) -> Option<lc_audio::tap::MixTap>;
```

- `dispatch` depuis le fil des raccourcis (P5) : une action qui échoue (son pas `ready`, aucun
  moteur) est journalisée, jamais remontée ; elle ne bloque jamais : le son est récupéré et
  décodé dans son propre fil (`soundboard-stream`), et un échec de récupération ou de décodage
  n'est que journalisé (plus l'état `failed` pour un fichier illisible).
- `bindings` : un raccourci par son qui en a un (libellé : son titre), puis un par catégorie
  avec un raccourci aléatoire (libellé : le nom de la catégorie), tirés de la dernière synchro.
- `reapply_for_session(app)` est appelé après chaque synchro qui change la soundboard, y compris
  quand la guilde active change.

### `mix_tap` (piste A2 de l'enregistreur, P8)

- Blocs de 480 trames (10 ms) en `f32` stéréo entrelacé à 48 kHz, **le mixage de la soundboard
  avant les volumes micro et casque** (les gains par son sont appliqués).
- Chaque bloc porte l'horodatage QPC de sa première trame (`TapBlock`), et
  `MixTap::qpc_frequency()` donne la fréquence. Les blocs d'un tick sont étalés sur le temps qui
  précède ce tick ; les horodatages avancent trame par trame tant qu'ils restent à moins de 20 ms
  de l'horloge, sinon ils se recalent (après un silence, par exemple) ; un recalage ne coupe
  pas le bloc en cours. Quand le moteur n'a plus rien à faire, le dernier bloc d'un son,
  incomplet, est complété de silence et publié ; rien n'est écrit au repos : un trou
  d'horodatage est un silence.
- Anneau SPSC de 200 blocs (2 s) : l'écrivain ne bloque jamais ; un lecteur en retard d'un anneau
  entier perd les plus anciens, comptés par `MixTap::lost()`. Un bloc réécrit pendant sa lecture
  est compté perdu, jamais rendu déchiré (seqlock en atomiques).
- **Un seul lecteur** : un nouvel appel remplace la prise précédente. `None` sans moteur.

### Commandes et événements (fenêtre board seulement)

| Commande | Entrée | Sortie |
|---|---|---|
| `soundboard_play` | `{ itemId }` | `()` ou erreur `not_cached`, `unknown_item`, `no_engine` |
| `soundboard_preview` | `{ itemId }` | `()` ou les erreurs de `soundboard_play` |
| `soundboard_stop`, `soundboard_pause_toggle`, `soundboard_replay`, `soundboard_next`, `soundboard_previous` | `{}` | `()` |
| `soundboard_random` | `{ categoryId: string \| null }` | `()` |
| `soundboard_playback_get` | `{}` | `Playback` |
| `soundboard_cache_get` | `{}` | `{ items: { [itemId]: "ready" \| "pending" \| "failed" } }` |
| `soundboard_outputs_get` | `{}` | `{ outputs: [{ id, name, default }] }` |

- `Playback = { playing: [{ itemId, positionMs, durationMs, paused }], mode: "cut" | "overlap" }`.
  Pour un son lu en flux, `durationMs` est la durée annoncée par le serveur (`durationSec`), 0
  quand elle est inconnue.
- `soundboard_stop` annule aussi les sons et aperçus demandés qui ne sont pas encore remis au
  moteur (URL en cours d'ouverture, premiers 100 ms en cours de décodage) : aucun ne démarre
  après l'arrêt. L'arrêt compte une annulation et envoie `Stop` sous le verrou de `Sounds`
  (`cancel_plays_then`), et la remise d'un son vérifie sous ce même verrou qu'aucune annulation
  n'est venue depuis sa demande (`unless_cancelled`) : elle passe avant les deux, ou jamais. Le
  son refusé arrête son téléchargement.
- `overlay://soundboard-playback` (`Playback`), `overlay://soundboard-cache` (même charge que
  `soundboard_cache_get`), `overlay://soundboard-changed` (`{ guildId }`).
- `soundboard_outputs_get` **n'est pas dans le contrat** : la section de réglages en a besoin pour
  lister les sorties du casque (liste vide hors Windows).
- Vu-mètre des réglages (hors contrat aussi) : `soundboard_meter_start` → `{ voice: "ok" |
  "apo_missing" | "apo_disabled" | "mic_failed" | "off_screen" }` ouvre le micro de l'APO (flux
  de capture vidé toutes les 20 ms) tant que son **bail de 2 s** (`METER_LEASE_MS`) est renouvelé
  (`apo_disabled` : APO coupée ou à réparer, micro laissé fermé ; `mic_failed` : micro qui ne
  s'ouvre pas, ou micros équipés tous débranchés ou désactivés dans Windows). La page l'appelle quand elle
  s'affiche ; un second appel renouvelle le bail sans rouvrir le micro, mais si l'APO est
  désormais absente ou coupée, il referme le flux ouvert et répond ce statut (le vu-mètre continue
  pour les sons). Chaque `soundboard_levels_get` renouvelle le bail d'un vu-mètre qui tourne
  (jamais il n'en démarre un) : une page qui ne lit plus les niveaux depuis 2 s (fermée, cachée,
  plantée) referme le micro. Le shell ne se fie pas à la visibilité vue par la page (WebView2
  peut ne pas passer `hidden` quand la fenêtre est réduite) : tableau caché ou réduit, un
  `soundboard_levels_get` arrête le vu-mètre et referme le micro (`running: false`), et
  `soundboard_meter_start` ne lance ni le helper ni le micro et répond `off_screen` (pas une
  erreur : la page attend le retour du tableau). Le tableau est revérifié après le helper,
  qui est lent : caché pendant qu'il tourne, rien ne s'ouvre non plus (`off_screen`). Le
  tableau revenu, le prochain `soundboard_meter_start` rouvre le micro.
  `soundboard_meter_stop` le referme aussitôt (l'arrêt de l'app aussi).
  `soundboard_levels_get` → `{ running, voiceDb, soundDb, voiceLufs, micGainDb }` (`null` :
  silence, inconnu ou muet), même quand le vu-mètre ne tourne pas. `soundDb` est le niveau RMS
  du mélange **mono** `(G + D) / 2` que reçoit le micro, trame par trame, au gain du micro : un
  son stéréo large s'y lit comme l'entendent les amis, et un son dont les deux côtés s'annulent
  n'y montre rien. Aucun autre chemin n'ouvre le micro.
- Aperçu (`soundboard_preview`, hors contrat : le son de test des réglages) : un son du soundboard
  actif, trouvé et lu en flux comme pour `soundboard_play` (mêmes erreurs), joué dans un mélangeur à
  part (un aperçu à la fois : un nouveau remplace le précédent ; `soundboard_stop` l'arrête aussi).
  Il va **dans le casque seulement**, au volume du casque (à 0 dB quand ce volume est muet :
  `monitorGainDb` à `null` coupe les sons, pas l'aperçu, qui a son propre gain `preview_gain` dans
  `lc-audio`), même si « Écouter dans le casque » est coupé (la sortie est ouverte le temps de
  l'aperçu, la choisie ou celle par défaut). Il ne va **jamais** dans l'anneau du micro, jamais dans
  la prise de l'enregistreur (`mix_tap`), n'appuie jamais sur le push-to-talk et ne coupe jamais la
  voix ; il n'apparaît pas dans `Playback`. Son niveau compte dans `soundDb` comme s'il allait au
  micro (mélange envoyé au micro + aperçu, au gain du micro borné), et il compte comme audible (sa
  fuite du casque vers le micro n'est pas apprise comme la voix). Un vrai son et un aperçu peuvent
  jouer ensemble : le vrai va au micro comme d'habitude. Tant qu'un aperçu joue seul, ou survit au
  vrai son, le casque (ou l'horloge) donne le rythme ; un vrai son qui commence ou finit pendant un
  aperçu n'y met aucun trou (l'avance du casque se remplit des trames suivantes de l'aperçu, et ses
  trames en attente sortent avant que le casque ne reprenne le rythme). Le moteur se rendort quand
  ni son ni aperçu ne joue.
- Hypothèse sur `FillController` : au premier tick où un vrai son joue, il donne des trames à
  l'anneau (le micro en prend toujours dès ce tick dans les tests). Un tick où le micro ne
  prendrait rien laisserait l'aperçu sans trames ce tick-là : un trou d'un tick (2 à 5 ms) dans
  le casque, au début du vrai son.

### Réglages (`settings_get` / `settings_set`, section `soundboard`)

| Champ | Défaut | Bornes |
|---|---|---|
| `outputId` | `null` (sortie par défaut) | id WASAPI ou `null` |
| `monitor` | `true` | écouter dans le casque |
| `micMode` | `"voice"` | `"voice"` (suivre ma voix) ou `"fixed"` |
| `micOffsetDb` | `0` | entier `-20..=12` (dB par rapport à la voix) |
| `micGainDb` | `0` | entier `-40..=12` (dB, mode fixe) ou `null` (muet) |
| `monitorGainDb` | `0` | entier `-40..=6` (dB) ou `null` (muet) |
| `voiceLufs` | `null` | nombre `-70..=0` (LUFS, appris, jamais réglé à la main) ou `null` |
| `mode` | `"cut"` | `"cut"` ou `"overlap"` |
| `muteVoice` | `false` | voix coupée tant qu'un son joue |
| `pushToTalk` | `false` | |
| `pushToTalkKey` | `null` | un `KeyboardEvent.code` que `lc-win-audio::keys` sait presser |
| `pushToTalkReleaseMs` | `300` | `0..=2000` |

Un patch invalide est refusé en entier ; un champ invalide du fichier de configuration garde sa
valeur par défaut seul, avec un avertissement. `settings_set` refuse `voiceLufs` : seul
l'apprentissage l'écrit. Les anciens `micVolume` / `monitorVolume` (en %) sont des clés inconnues,
ignorées comme les autres : les valeurs par défaut s'appliquent (« Suivre ma voix » à 0 dB), et la
sauvegarde suivante ne les écrit pas. La touche du push-to-talk est enregistrée par sa place
(`KeyboardEvent.code`, pressée par scan code) et affichée comme la disposition du clavier l'imprime
(`navigator.keyboard.getLayoutMap()` : la touche A d'un clavier AZERTY se lit « A », pas « Q ») ;
sans cette carte, par son caractère sur un clavier américain.

## Tests

- `crates/lc-audio/tests/` : un fichier par pièce (`decode.rs`, `mixer.rs`, `fill.rs`, `drift.rs`,
  `engine.rs`, `tap.rs`, `ptt.rs`, `select.rs`, `properties.rs` pour les bornes,
  `microphones.rs` pour plusieurs lecteurs à des fréquences différentes), chacun avec son
  en-tête « Protects ». Le cœur
  est testé avec un vrai anneau (`OwnedRing` lu par `process_block`, comme l'APO), un modèle de
  casque à sa propre horloge et la prise de l'enregistreur.
- `crates/lc-audio/tests/fixtures/` : fichiers de référence faits par ffmpeg comme le serveur
  normalise les médias, 1 s chacun : `tone-440-mono-44k1.mp3` (MP3 mono 44,1 kHz, tag ID3v2),
  `tone-440L-1000R-48k.m4a` (AAC stéréo 48 kHz, 440 Hz à gauche, 1000 Hz à droite),
  `video-660-mono-32k.mp4` (image H.264 puis son AAC mono 32 kHz), `video-silent.mp4` (image
  sans son).
- `crates/lc-audio/src/feed.rs` (tests en fin de module) : ordre des trames à travers le
  bouclage de l'anneau, l'écrivain n'écrase jamais ce qui n'est pas lu, anneau à sec qui attend
  la fin, écrivain lâché qui finit le son après ses trames, lecteur lâché vu par l'écrivain,
  échantillons rendus finis et bornés.
- `apps/lc-overlay/src/soundboard/stream.rs` : un son lu en flux donne les mêmes échantillons
  que `decode_bytes` sur le fichier entier (donc `decode_stream` contre le décodage complet) et
  le même volume que `mic_loudness` ; l'anneau ne tient jamais plus de `FEED_FRAMES` ; un son
  lâché arrête la lecture du fichier avant sa fin ; un son refusé n'est plus décodé ; un son
  plus court que `START_FRAMES` part entier ; un fichier qui n'est pas un son le dit.
  `HttpSource` contre un petit serveur HTTP local : lecture au fil de l'eau, reprise par `Range`
  après une connexion coupée, saut lointain par `Range` et saut court lu sur place, serveur qui
  ignore `Range` refusé, 401/403, 404 et 5xx distingués, URL non HTTP refusée.
- `apps/lc-overlay/src/soundboard/sounds.rs` : emplacement de l'ancien dossier de cache, sa
  suppression (et rien d'autre), `audioUrl` préférée à `mediaUrl`, états `ready` / `pending` /
  `failed`, fichier illisible `failed` mais pas un échec réseau, volume gardé seulement pour un
  son joué en entier, arrêt qui l'emporte sur un démarrage en route.
- `apps/lc-overlay/src/soundboard/mod.rs` : de bout en bout sur un faux serveur (`Opener` de
  test) et le moteur sur `NullIo` — rien n'est récupéré avant une lecture, chaque lecture
  récupère le son à nouveau et « Rejouer » relance le dernier, une vidéo ne lit que sa piste
  son, URL expirée re-signée une fois, URL proche de l'expiration re-signée avant l'ouverture,
  fichier illisible signalé au board, arrêt qui annule les sons en cours de décodage ou de
  remise, l'ancien dossier de cache n'est jamais recréé.
- `apps/lc-overlay/src/soundboard/devices.rs` : la règle d'ouverture sur un faux `Devices` ;
  `engine.rs` : le fil de mélange sur `NullIo`, et sous Windows `WinDevices` sur les vrais
  appareils (une sortie inconnue est introuvable, l'anneau est là ou introuvable).
- `crates/lc-win-audio` : formats et masques de haut-parleurs, flux du casque sur la sortie par
  défaut quand elle existe (jamais de son audible : du silence), table des touches, lecture de
  l'état d'une touche ; `send_key` n'est jamais appelé par un test (il taperait sur le bureau).
- `apps/lc-overlay/dev/tests/sound-engine-settings.test.mjs` : modèle de la section de réglages.

## Limites connues

- **Touches simulées** : une fenêtre lancée en administrateur ignore les touches de `SendInput`
  (UIPI), et certains anti-triches aussi. La section le dit à côté de l'interrupteur.
- **Overlay tué pendant un son avec push-to-talk** : la touche reste logiquement enfoncée pour
  Windows jusqu'au prochain appui de l'utilisateur sur cette touche ; aucun processus ne reste
  pour la relâcher. Un arrêt normal la relâche.
- **Client du micro en mode RAW** : le slot MFX n'est pas traversé, la soundboard n'y est pas
  entendue (limite de la P2).
- **Lecture en flux** (choix produit : aucun stockage) : un son part 0,2 à 0,4 s après l'appui
  (réseau, plus les 100 ms tamponnées), chaque lecture est un téléchargement, et sans serveur
  joignable aucun son ne joue.

## Matrice manuelle

Ce que les tests ne peuvent pas exécuter : un vrai micro avec l'APO installé (invite UAC,
redémarrage du son), un vrai casque et une vraie application en push-to-talk. À refaire à la main
sur un vrai PC à chaque changement du moteur :

| Essai | Attendu |
|---|---|
| Un son de 30 min joué en boucle, Discord sur le micro, casque branché | Aucun craquement ni décalage qui grandit, ni dans le micro (test micro de Discord) ni dans le casque |
| Overlay tué pendant un son | Le micro repasse tel quel en moins de 300 ms |
| Couper ma voix pendant un son | Voix coupée pendant le son, revenue juste après |
| Push-to-talk sur une touche de Discord | Discord transmet pendant le son et le délai, puis se tait |
| Casque débranché puis rebranché pendant un son | Le son continue dans le micro, le casque reprend |
| Changer la sortie du casque pendant un son | Le son passe sur la nouvelle sortie |
| Son de test du micro pendant un son | Le carillon dans le micro, le son de la soundboard reste dans le casque |
