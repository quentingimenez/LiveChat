# Volume des sons dans le micro : suivre la voix, dB, vu-mètre

## Pourquoi

Le curseur « Volume dans le micro » (0–200 %, gain linéaire) ne permet pas de jauger :
la moitié gauche du curseur ne couvre que des volumes très bas (50 % = −6 dB), et rien
ne dit si un son couvrira la voix ou restera inaudible. L'utilisateur veut que les sons
arrivent dans le micro à un volume cohérent avec sa voix, sans avoir à mesurer quoi que
ce soit lui-même, et garder un réglage fixe pour qui ne veut pas suivre la voix.

## Ce qu'on sait déjà

- Le serveur normalise chaque média audio à −18 LUFS intégrés, crête vraie −1,5 dB
  (`MEDIA_AUDIO_LOUDNORM_*`, `apps/lc-server/src/config.rs`) : tous les sons ont à peu
  près le même volume. Un seul gain suffit, pas de réglage par son.
- L'APO copie la voix propre (avant les sons) dans la section partagée (`read_tap`),
  dès qu'une application ouvre le micro équipé. La copie se lit par position, sans être
  vidée : l'enregistreur (piste A1) et un autre lecteur peuvent la lire en même temps.
- Le gain d'injection est appliqué par l'APO (`set_gain`, rampe intégrée), borné à ×4
  (+12 dB, `MAX_GAIN`). L'overlay plafonne aujourd'hui à 200 % (+6 dB).

## Objectifs

- Deux modes pour le volume des sons dans le micro :
  - **Suivre ma voix** (défaut) : le réglage est un écart par rapport à la voix, de
    −20 à +12 dB, 0 dB par défaut. L'overlay applique
    `gain = voix (LUFS) − (−18) + écart`, borné à [muet, +12 dB].
  - **Fixe** : le réglage est un gain en dB, de « muet » à +12 dB (pas de 1 dB de −40 à
    +12), qui ne tient aucun compte de la voix.
- Le volume de la voix est appris tout seul, sans action de l'utilisateur.
- Le volume dans le casque affiché et réglé en dB (« muet » à +6 dB, comme aujourd'hui).
- Un vu-mètre en direct, « Ma voix » / « Soundboard », pour vérifier.

## Hors champ

- Normalisation des sons côté overlay (le serveur la fait déjà).
- Compression ou correction dynamique pendant qu'un son joue.

## Anti-objectifs

- Demander à l'utilisateur de mesurer sa voix.
- Enregistrer la voix : seul un chiffre (son volume) est gardé.
- Ouvrir le micro en fond : l'apprentissage ne lit que ce qu'une application a déjà
  ouvert. Seule exception, voulue par l'utilisateur pour régler vite : tant que la page
  des paramètres est affichée et visible, le vu-mètre tourne et ouvre le micro s'il est
  fermé ; il le referme dès que la page est quittée, cachée ou que la page ne donne plus
  signe de vie.
- Gêner l'enregistreur de replay ou faire « pomper » les sons.

## Approches envisagées

- Vu-mètre seul : montre la réalité, mais l'utilisateur doit régler à l'oreille.
- Mesure demandée à l'utilisateur (« parle 5 s ») : refusé, l'utilisateur ne doit rien
  avoir à faire.
- Normalisation par son (comme Soundpad) : inutile, le serveur normalise déjà.
- Écart affiché + bouton « Caler sur ma voix » : rien ne bouge sans clic, mais il faut
  revenir cliquer quand le micro change.
- **Retenue** : volume de la voix appris en fond, gain suivi automatiquement (mode
  « Suivre ma voix »), plus un mode « Fixe » qui l'ignore, et le vu-mètre pour vérifier.

## Conception

**Apprendre la voix.** Un fil de l'overlay lit la copie de la voix toutes les ~100 ms
tant que la section partagée existe. Il calcule le volume selon BS.1770 (filtre K,
blocs de 400 ms, porte absolue −70 LUFS et porte relative −10 LU, ce qui écarte les
silences et le bruit de fond) sur une fenêtre glissante des ~3 dernières minutes de
parole. Une phrase n'est retenue qu'une fois suivie d'une pause, et jusqu'à 15 s : un
bruit stable, qui ne s'arrête jamais, n'est pas pris pour la voix. L'estimation n'est
publiée qu'après ~20 s de parole cumulée. Elle est
enregistrée dans les réglages (`soundboard.voiceLufs`, au plus une fois par minute et
à l'arrêt) pour être connue dès le démarrage suivant.

**Appliquer le gain.** En mode « Suivre ma voix », le gain est recalculé quand
l'estimation bouge de plus de 0,5 dB, et transmis à l'APO par `set_gain` (la rampe de
l'APO adoucit le changement). Voix encore inconnue : gain 0 dB. En mode « Fixe », le
gain est le réglage, comme aujourd'hui.

**Réglages (mes choix, sans compatibilité gardée).** `soundboard.micMode` :
`"voice"` | `"fixed"` ; `soundboard.micOffsetDb` : entier −20…+12 ; `soundboard.micGainDb` :
entier −40…+12 ou `null` pour muet ; `soundboard.monitorGainDb` : pareil, jusqu'à +6 ;
`soundboard.voiceLufs` : nombre ou `null`. Les anciens `micVolume` / `monitorVolume` en %
disparaissent et sont ignorés (décision de l'utilisateur) : tout le monde passe en
« Suivre ma voix » à 0 dB, sans conversion.

**Page.** Section Soundboard :

```
Volume des sons dans le micro   (•) Suivre ma voix   ( ) Fixe
  Sons par rapport à ma voix    ──────●──── 0 dB
  Ta voix : −24 LUFS (apprise en parlant) → gain appliqué −6 dB
  Ma voix ▕█████▁▁▏ −18 dB   Soundboard ▕████▁▁▁▏ −20 dB   [▶ Jouer…▾]
```

Voix pas encore entendue : « Ta voix n’a pas encore été entendue : parle, cette page
écoute ton micro ». Micro LiveChat non installé : le mode
« Suivre ma voix » est grisé, avec un renvoi vers la section « Micro (soundboard) ».

**Vu-mètre.** Pas de bouton : il démarre tout seul quand la page des paramètres est
affichée et visible ; si aucune application n'a le micro, l'overlay l'ouvre (capture
WASAPI partagée, `lc-win-audio`) et jette ce qu'il lit, pour que l'APO tourne. Il
s'arrête en quittant la page, quand la fenêtre est cachée ou réduite, et côté overlay
quand la page ne l'a pas relancé depuis 2 s (bail renouvelé par chaque lecture des
niveaux) : une page plantée ou fermée ne laisse jamais le micro ouvert.
Le fil de mixage range le niveau de ce qu'il envoie au micro (gain appliqué) dans des
atomiques ; pas de seconde copie du mix. Un événement `soundboard:levels`
`{ voiceDb, soundDb }` part ~20 fois par seconde ; la page applique la balistique
(montée immédiate, descente ~20 dB/s, crête retenue 1 s). Liste des sons de la guilde
active et bouton « Jouer » à côté, pour comparer sans quitter la page : ce son de test est
un **aperçu** (décision de l'utilisateur) — il joue seulement dans le casque, même si
« Écouter dans le casque » est coupé, n'est jamais envoyé au micro ni à l'enregistreur,
n'appuie pas sur le push-to-talk, mais la barre « Soundboard » montre le niveau qu'il
aurait dans le micro (gain appliqué).

## Tests (le test d'abord)

- Rust, pur : volume BS.1770 d'un signal connu (sinus 1 kHz à −20 dBFS ≈ −20 LUFS ;
  silence → aucune estimation ; parole hachée de silences = même volume que sans les
  silences), seuil des 20 s, fenêtre glissante, formule du gain et ses bornes, mode
  fixe qui ignore la voix, conversion d'un ancien réglage en %, lecture des réglages
  invalides.
- Rust : niveau publié par le moteur pendant un son puis retombé ; le lecteur de voix
  et l'enregistreur lisent la même copie sans se gêner.
- JS (`node:test`) : dB ↔ position des curseurs, libellés, bascule de mode, messages
  (voix inconnue, micro non installé), balistique du vu-mètre.
- À la main (Windows) : Discord en vocal, parler une minute, l'estimation apparaît et
  le gain suit ; changer le volume du micro dans Windows, le gain suit ; mode fixe
  inchangé ; l'enregistreur garde A1 et A2 pendant le test.

## Laissé au constructeur

Taille et couleurs des barres (charte de l'overlay), noms des commandes Tauri,
découpage exact entre modules.
