# App Android : partager vers LiveChat

Sur Android, le menu Partager d'une app (TikTok, YouTube, la galerie…) peut
envoyer un lien ou un fichier à LiveChat **sans quitter cette app** : un appui
sur « LiveChat · Jouer » ou « LiveChat · Board », un court message « Envoi à
LiveChat… », et c'est tout. C'est l'équivalent Android du
[Raccourci iOS](ios-share-shortcut.md).

Deux cibles dans le menu Partager :

- **LiveChat · Jouer** : le média part dans la file de lecture et s'affiche sur
  le stream.
- **LiveChat · Board** : le média rejoint la bibliothèque du serveur, sans être
  joué.

L'app n'a aucun droit d'administration : elle utilise un **jeton d'ingestion**
limité à l'envoi de médias, révocable à tout moment depuis la board.

## Prérequis

- Android 8 ou plus récent.
- Un serveur LiveChat joignable depuis le téléphone, **en `https://`** : l'app
  refuse une adresse `http://`.
- Un compte membre de la guilde avec le droit d'envoyer un média, et la board
  de l'overlay sur un PC pour l'appairage.

## Installation

L'app n'est pas sur le Play Store : c'est un fichier APK publié dans les
[releases GitHub](https://github.com/quentingimenez/LiveChat/releases).

1. Sur le PC, ouvrir la board : **Mon profil → Ajouter un appareil → Android →
   Configurer**.
2. Scanner le premier QR code (« 1. Installer l'app ») avec l'appareil photo du
   téléphone : il télécharge `livechat-android.apk`.
3. Ouvrir le fichier téléchargé. Android demande d'autoriser l'installation
   depuis le navigateur (« sources inconnues ») : l'accepter pour cette fois.
   Play Protect peut afficher un avertissement, l'app n'étant pas distribuée par
   Google.

## Appairage

1. Ouvrir l'app LiveChat sur le téléphone, puis **Scanner le QR code**.
2. Scanner le second QR code de la board (« 2. Appairer »). Il est valable
   10 minutes et ne sert qu'une fois.
3. L'app affiche « Appairé à … ». Le téléphone apparaît dans **Mon profil → Mes
   appareils** avec l'étiquette « Android ».

Sans scanner (téléphone sans services Google) : saisir dans l'app l'adresse du
serveur et le code affichés sous les QR codes.

Le QR code d'appairage contient un lien
`livechat://pair?server=<adresse>&code=<code>` : l'ouvrir sur le téléphone
appaire aussi l'app.

## Utilisation

Dans n'importe quelle app : **Partager**, puis « LiveChat · Jouer » ou
« LiveChat · Board ». Sont acceptés : un lien (le premier lien `http(s)` du
texte partagé), une ou plusieurs images, vidéos ou fichiers audio (20 au plus
par partage, envoyés l'un après l'autre).

- L'envoi d'un fichier affiche une notification de progression.
- En cas d'échec (jeton révoqué, média refusé, réseau, serveur occupé), une
  notification donne la raison et un bouton **Réessayer**.
- Si l'app source est quittée pendant la préparation d'un gros fichier, Android
  peut refuser de lancer l'envoi : la même notification propose **Réessayer**,
  le fichier préparé est conservé.
- Android décide de la place de LiveChat dans le menu Partager ; un appui long
  sur la cible permet de l'épingler.

Sur Android 13 et plus récent, l'app demande l'autorisation d'afficher des
notifications. Sans elle, les envois fonctionnent, mais un échec n'est signalé
que par un court message à l'écran.

## Mise à jour

L'app vérifie une fois par jour, et à chaque ouverture, si une version plus
récente est publiée (fichier `version.json` de la release `android-latest`).
Elle affiche alors une notification et un bouton « Télécharger la version … »
qui ouvre l'APK ; Android l'installe par-dessus l'ancienne, l'appairage est
conservé.

## Révoquer un téléphone

- Depuis la board : **Mon profil → Mes appareils → Révoquer** sur la ligne
  « Android ». Le prochain partage échoue avec « Ce téléphone n’est plus
  autorisé ».
- Depuis le téléphone : **Dissocier ce téléphone** dans l'app. Le jeton est
  effacé du téléphone ; le révoquer aussi dans la board s'il ne doit plus
  servir.

Appairer de nouveau le même téléphone remplace son ancien appairage.

## Limites

- Taille maximale d'un fichier : celle du serveur et du proxy placé devant
  (100 Mo derrière Cloudflare gratuit), comme pour iOS.
- Installation hors Play Store : autorisation « sources inconnues » et
  avertissement Play Protect possibles.
- Un serveur en `http://` ne peut pas être appairé.
- Le scanner de QR code utilise les services Google du téléphone ; sans eux,
  saisie manuelle.

## Sécurité

- Le jeton d'ingestion est chiffré par une clé du Keystore Android, n'est jamais
  écrit dans un journal et n'est pas sauvegardé par Android.
- L'app ne parle qu'au serveur appairé, en `https://`, et à GitHub pour lire
  `version.json`.
- Le QR code est généré par la board elle-même : le code d'appairage n'est
  envoyé à aucun service tiers.

## Développement

Le projet Gradle est dans [`android/`](../android) :

| Module | Rôle |
| --- | --- |
| `android/core` | Kotlin pur : extraction du lien partagé, lien d'appairage, client HTTP d'ingestion, phrases d'erreur, suivi de l'ingestion, versions |
| `android/app` | L'app : cibles de partage, service d'envoi, notifications, stockage du jeton, écran d'appairage |

Commande de vérification unique, celle de la CI (job `android`) :

```bash
cd android && ./gradlew verify
```

Elle lance ktlint, Android Lint, les tests unitaires des deux modules et le
build debug. Il faut un JDK 21 et le SDK Android (`ANDROID_HOME`) ; l'image
Coder du projet les contient.

| Test | Commande | En CI |
| --- | --- | --- |
| Unitaires et propriétés (`android/core`), Robolectric (`android/app`) | `./gradlew verify` | job `android` |
| Mutation de `android/core` (PIT), chaque survivant tué ou justifié dans `scripts/pitest-report.py` | `./gradlew :core:pitest`, puis depuis la racine du dépôt `python3 android/scripts/pitest-report.py` | job `android` |
| Bout en bout sur émulateur (`android/app/src/androidTest`) | `./gradlew :app:connectedDebugAndroidTest` | jobs `android (émulateur API 26)` et `android (émulateur API 35)` |
| Couverture des tests unitaires (JaCoCo, `core` et Robolectric de `app`) : `core/build/reports/jacoco/test/html/` et `app/build/reports/coverage/test/debug/` | `./gradlew coverage` (après `verify`, qui enregistre la couverture) | job `android` (artefact `coverage-android`, sans seuil) |
| Audit des dépendances livrées dans l'APK (`android/app/gradle.lockfile`) | OSV-Scanner | job `android (audit)` |

### Changer une dépendance

Chaque fichier téléchargé par Gradle est comparé à
`android/gradle/verification-metadata.xml`, et ce qui est livré dans l'APK est
verrouillé dans `android/app/gradle.lockfile`. Après un changement de version
dans `android/gradle/libs.versions.toml` :

```bash
cd android
./gradlew --write-verification-metadata sha256 ktlintCheck verify :core:pitest :app:assembleRelease :app:assembleDebugAndroidTest
./gradlew :app:dependencies --configuration releaseRuntimeClasspath --write-locks
```

Gradle n'enregistre pas certains fichiers BOM et POM parents des plugins : un
build depuis un cache vide les refuse alors. `scripts/add-verification-entries.py`
lit la liste dans le journal du build et les ajoute ; relire le diff, chaque
fichier ajouté devient un fichier de confiance.

## Release et clé de signature

`android` est un composant de release comme les autres (voir
[`.claude/skills/release/SKILL.md`](../.claude/skills/release/SKILL.md)) : sa
version est dans `android/version.json`, son tag est `android-vX.Y.Z`. Sur ce
tag, [`android.yml`](../.github/workflows/android.yml) construit l'APK, le signe
dans une étape à part et publie :

- la release `android-vX.Y.Z` avec `livechat-android-X.Y.Z.apk` ;
- la release glissante `android-latest` avec `livechat-android.apk` (le fichier
  du QR code d'installation) et `version.json` (lu par les apps installées).

Aucune des deux n'est marquée *Latest* : ce drapeau reste réservé à l'overlay.

Un lancement manuel du workflow (`gh workflow run android.yml --ref <branche>`)
construit et signe un APK sans rien publier : il reste en artefact du run, pour
l'essayer sur un téléphone avant une release.

### Créer la clé (une seule fois)

Android n'installe une mise à jour que si elle est signée par la même clé que
la version installée. La clé est créée une fois, sur le PC de la personne qui
publie :

```powershell
powershell -File android\scripts\new-signing-key.ps1
```

Le script ne demande rien : il tire un mot de passe au hasard, crée le fichier
de clés hors du dépôt (`livechat-android-release.p12` dans le dossier
personnel) et range le mot de passe à côté, dans
`livechat-android-release.p12.password.txt`, sans l'afficher. Il écrit
l'empreinte du certificat dans `android/release-certificate.sha256` (à
committer) et enregistre la clé et son mot de passe dans les secrets GitHub
`ANDROID_KEYSTORE_BASE64` et `ANDROID_KEYSTORE_PASSWORD`. Le workflow refuse de
publier un APK dont le certificat n'a pas cette empreinte.

**Conserver le fichier de clés et son mot de passe** (gestionnaire de mots de
passe) : s'ils sont perdus, la version suivante ne peut plus s'installer
par-dessus l'ancienne et chaque téléphone doit désinstaller l'app.
