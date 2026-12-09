# POC soundboard P0 — APO sur le micro — Rapport GO / NO-GO

- **Date** : 2026-12-06
- **Périmètre** : spike autonome `spikes/mic-apo/` (ignoré par git : crates `shared`, `apo`,
  `tool`). Aucun autre fichier du dépôt n'a été modifié.
- **Question** : un effet audio Windows (APO) posé sur le point de capture du micro peut-il
  injecter les sons de la soundboard dans toutes les applications (Discord en premier), comme
  Soundpad, avec une mémoire partagée alimentée depuis la session utilisateur ?
- **Point de capture testé** : uniquement *Voicemeeter Out B1* (VB-Audio VAIO, point virtuel),
  choisi par l'utilisateur. Le vrai micro matériel n'a pas été touché.

## Verdict

**GO**, avec trois changements de plan (détaillés plus bas) :

1. **Emplacement MFX, pas EFX.** Sur B1, le slot EFX n'est jamais instancié par audiodg. Les
   slots SFX et MFX le sont.
2. **Objet COM agrégeable écrit à la main.** audiodg crée les SFX et MFX par agrégation COM
   (`pUnkOuter` non nul, IID `IUnknown`). La macro `#[implement]` de windows-rs refuse
   l'agrégation, et un refus fait échouer l'ouverture du flux de capture de l'application.
3. **La mémoire partagée garde son handle ouvert.** Un objet nommé perd son nom dès que son
   dernier handle est fermé, même si une vue reste projetée. La première version fermait le
   handle après `MapViewOfFile`, et la session utilisateur recevait « fichier introuvable ».

**Réserve principale** : un client qui ouvre le micro en mode **RAW** contourne le MFX, et ne
reçoit donc pas les sons (mesuré, voir § RAW). Discord ne capture pas en RAW.

## Matrice

| Critère du plan | Verdict | Preuve |
|---|---|---|
| L'APO se charge dans audiodg | **GO (MFX)** | Matrice : EFX et EFX composite jamais instanciés (0 ligne de journal) ; SFX et MFX instanciés |
| Injection audible dans le micro | **GO** | Tonalité intégrée de 1000 Hz capturée sur B1 à 0,2000 (amplitude attendue 0,2) |
| On l'entend dans Discord | **GO** | Test micro de Discord : l'utilisateur entend le WAV joué par `micspike play` |
| Producteur en session utilisateur → APO | **GO** | Tonalité de 440 Hz écrite dans l'anneau : 0,3000 sur B1 ; 384 000 trames consommées en 8,00 s pour 8,00 s de temps réel, 0 sous-alimentation |
| Mémoire partagée ouverte depuis la session utilisateur | **GO** | `micspike open` : lecture-écriture accordée ; objet `\BaseNamedObjects\LiveChatMicApoSpike` (journal de l'APO, via `NtQueryObject`) |
| Refus en basse intégrité | **GO** | `micspike lowtest` (jeton S-1-16-4096) : « Accès refusé » en lecture et en écriture |
| Producteur mort → micro inchangé | **GO** | Un `play --replace` interrompu par Ctrl+C a laissé `mode=2` ; le battement de cœur périmé (> 300 ms) remet le micro tel quel (test unitaire `stale_producer_means_pass_through_even_in_replace_mode`) |
| Survie au redémarrage d'Audiosrv | **GO** | Deux mises à jour de la DLL (arrêt et relance d'Audiosrv seul) : l'APO se recharge, Discord reprend |
| Clients en mode RAW | **NO-GO sur B1** | Tonalité à −64 dB : 0,0006 en capture par défaut, 0,0000 en capture RAW |
| Capture par processus (enregistreur P8) | **GO** | `ActivateAudioInterfaceAsync` + `VAD\Process_Loopback` : flux continu d'un jeu et de Discord, 400 paquets en 4 s, aucun timeout |
| Smart App Control | **Noté** | Désactivé sur le PC de test (`VerifiedAndReputablePolicyState = 0`) : la DLL non signée se charge. Avec SAC actif, non testé |
| Effet de la suppression de bruit de Discord (Krisp) | **Non mesuré** | Le WAV est entendu ; la comparaison avec et sans suppression de bruit n'a pas été rapportée |
| Désinstallation : registre identique | **GO (FxProperties)** | FxProperties de B1 identiques à l'état d'avant ; clés COM et APO supprimées, DLL supprimées ; toutes les sorties toujours présentes. Dans Properties, une valeur non documentée est apparue, voir § Désinstallation |
| Débranchement, veille | **Non testé** | B1 est virtuel (pas de débranchement possible) ; veille non testée |
| Chrome WebRTC, OBS, Enregistreur Windows | **Non testé** | Seul Discord a été écouté |

## Environnement

| Élément | Valeur |
|---|---|
| OS | Windows 11, build 26200 |
| Point de capture | Voicemeeter Out B1 (VB-Audio VAIO), float 32 bits, 48 kHz, 2 canaux, blocs de 480 trames |
| FxProperties de B1 avant l'essai | Clé présente mais vide (aucun APO du fabricant) |
| Rust | stable MSVC, `windows` / `windows-core` 0.62.2, `+crt-static`, `panic = "abort"` |

## Ce qui a été construit

- **`shared`** (`forbid(unsafe_code)`) : l'en-tête `#[repr(C)]` fait uniquement d'atomiques, un
  anneau producteur de 2¹⁷ échantillons, un anneau « micro propre » de 2¹⁸ échantillons, et la
  fonction pure `process` (modes tonalité, ajout, remplacement, transparent). Le battement de
  cœur du producteur expire après 300 ms ; gains et échantillons sont bornés, les NaN mis à 0.
  7 tests unitaires, dont un saboté pour vérifier qu'il échoue.
- **`apo`** (cdylib) : l'objet COM écrit à la main dans `com.rs` (IUnknown non délégant, vtables
  statiques d'`IAudioProcessingObject`, `…RT`, `…Configuration` et `IAudioSystemEffects2`, qui
  délèguent à l'objet externe), une fabrique qui accepte l'agrégation, et un journal dans
  `%ProgramData%`.
- **`tool`** (`micspike`) : installation et désinstallation avec sauvegarde exacte des clés
  FxProperties, mise à jour de la DLL, matrice d'emplacements, état de l'APO, tonalité, lecture
  d'un WAV, lecture du micro propre, capture WASAPI avec détecteur de Goertzel, capture par
  processus, test en basse intégrité, et un `selftest` qui charge la DLL dans l'outil et la pilote
  comme audiodg, en mode agrégé et non agrégé.

## Résultats détaillés

### Emplacement : EFX absent, SFX et MFX chargés

La matrice installe chaque variante tour à tour, redémarre le moteur audio et capture B1 :

| Variante | Instanciée | Tonalité capturée |
|---|---|---|
| EFX, EFX composite | non (0 ligne de journal) | 0,0 |
| SFX, SFX composite | oui | 0,0 (création refusée par la première version, non agrégeable) |
| MFX, MFX composite | oui | échec d'ouverture du flux : `CLASS_E_NOAGGREGATION` |

Une fois l'agrégation gérée, le MFX donne 0,2000 sur B1. Le MFX a une instance par mode de
traitement : Discord et l'outil de capture partagent la même instance (`instances=1`), donc
**un seul lecteur de l'anneau**, ce qui convient à `lc-mic-ring`. Un SFX a une instance par flux
et demanderait un anneau diffusé à plusieurs lecteurs.

**Conséquence** : si l'APO refuse sa création, l'application ne peut plus ouvrir le micro. L'APO
final ne doit jamais faire échouer `CreateInstance` ni `LockForProcess`. Sans mémoire partagée,
il doit laisser passer le micro.

### Mémoire partagée

- Section nommée `Global\…` adossée au fichier d'échange, SDDL
  `D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GRGW;;;<SID utilisateur>)S:(ML;;NWNR;;;ME)`.
  Le SID de l'utilisateur est lu dans HKLM, où l'installateur l'écrit.
- **Le handle reste ouvert pendant toute la vie d'audiodg.** `micspike nametest` le démontre :
  avec le handle ouvert, `OpenFileMappingW` réussit ; une fois le handle fermé, la vue toujours
  projetée, `OpenFileMappingW` échoue en « introuvable ». Le journal de l'APO montre que l'objet
  est bien dans l'espace global (`\BaseNamedObjects\…`) : audiodg n'a pas d'espace de noms privé.
- Un fichier projeté dans `%ProgramData%` marche aussi (vérifié en étape intermédiaire). Il a été
  écarté : écritures sur disque, et un utilisateur peut créer le fichier avant l'APO.
  `Global\` exige `SeCreateGlobalPrivilege` pour créer, ce qu'un utilisateur standard n'a pas.
- L'en-tête est remis à zéro à chaque démarrage d'audiodg, et l'APO démarre en mode transparent :
  aucun son ajouté tant qu'un producteur n'écrit pas.

### RAW

Un client qui demande `AUDCLNT_STREAMOPTIONS_RAW` (accepté par B1) reçoit le micro avant tout
SFX ou MFX. Mesure, avec l'anneau joué à un gain de 0,002 pour rester inaudible dans Discord :
capture par défaut, tonalité de 440 Hz à 0,0006 ; capture RAW, 0,0000.

À faire en P2 :

- refaire la matrice sur un **micro matériel**, où l'EFX pourrait être instancié. Hypothèse à
  vérifier : d'après la documentation de Microsoft, l'EFX reste appliqué aux flux RAW ;
- relever quelles applications capturent en RAW, et l'écrire dans les réglages comme limite
  connue si aucun emplacement ne couvre le RAW.

### Sous-alimentation

0 trame manquante sur deux lectures de 8 et 9 s. Le compteur cumulé (26 400 trames) vient des
lectures de l'utilisateur. Il compte aussi les 60 ms de vidange en fin de lecture et la fenêtre
de 300 ms qui suit un producteur tué par Ctrl+C. En P1, il faudra séparer ces causes des vrais
manques.

### Désinstallation

`micspike uninstall` restaure les valeurs sauvegardées, supprime les clés COM et APO, redémarre
tout le moteur audio (AudioEndpointBuilder compris, puis relance des services dépendants),
supprime les DLL. Comparaison des clés de B1 avec le relevé fait avant toute installation :

- **FxProperties** : identique (vide avant comme après).
- **Properties** :
  - `{194ef948-7cdb-403e-9f47-19418f7b24fd},1` et `,2` ont changé. Ce sont un compteur et un
    horodatage gérés par Windows : ils changent de la même façon sur trois points de capture
    jamais touchés, et l'horodatage correspond au dernier démarrage du service audio.
  - `{b3f8fa53-0004-438e-9003-51a46e139bfc},9` (DWORD 20) est apparue sur B1 seulement. Cette
    propriété n'est pas documentée. L'installateur ne l'écrit pas : il ne touche que les neuf
    clés FX suivies et `Disable_SysFx`. Windows l'a donc écrite, mais le déclencheur n'est pas
    établi (installation, essais de la matrice, ou utilisation de B1 par Discord et Voicemeeter).

À faire en P2 : refaire un cycle installation puis désinstallation sur un point de capture que
rien d'autre n'utilise, en relevant tout Properties avant et après, pour attribuer cette valeur.
Ce relevé fait partie de la matrice manuelle de la P2 ([`soundboard-mic.md`](soundboard-mic.md)).
Une restauration complète de Properties est à écarter : elle remettrait des horodatages périmés.

## Changements à reporter dans le plan

| Étape | Changement |
|---|---|
| P1 `lc-mic-ring` | Un seul lecteur par mode (MFX) ; garder les slots de lecteurs pour un repli SFX. Séparer les compteurs de manque (vrai manque, vidange, producteur mort). Suivi : avec plusieurs micros, les lecteurs ont des fréquences différentes ; la disposition 2 donne un anneau à chaque slot ([`soundboard-mic.md`](soundboard-mic.md)) |
| P2 `lc-mic-apo` | Slot **MFX** (clés `{d04e05a6-…},6` et modes `{d3993a3f-…},6`) ; objet COM **agrégeable** écrit à la main, sans `#[implement]` ; ne jamais échouer à la création ; handle de section gardé ouvert ; mode transparent au démarrage |
| P2 `lc-mic-setup` | Mise à jour de la DLL : redémarrer **Audiosrv seul**, avec relance de ses dépendants (`net stop /y` les laisse arrêtés). Ne pas redémarrer AudioEndpointBuilder : ce redémarrage a fait disparaître tous les périphériques de lecture de l'utilisateur jusqu'à la relance de Voicemeeter et de Sonar. Suivi : Audiosrv seul suffit aussi quand les clés du point de capture changent (mesuré, voir « Pourquoi Audiosrv seul » dans [`soundboard-mic.md`](soundboard-mic.md)) |
| P2, matrice manuelle | Micro matériel ; RAW ; Chrome WebRTC, OBS, Enregistreur Windows ; veille ; Smart App Control actif (signature) |

Les changements P2 sont repris dans [`soundboard-mic.md`](soundboard-mic.md), avec la matrice
manuelle à refaire.
| P8 enregistreur | Capture par processus validée ; le micro propre est lu dans l'anneau de l'APO (lecture vérifiée, B1 était silencieux) |
