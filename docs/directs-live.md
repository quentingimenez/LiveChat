# Directs live : TikTok, YouTube et Twitch

Aujourd'hui, LiveChat ne sait jouer que des médias qui ont une fin : une vidéo,
une image, un son. Un direct fonctionne autrement — il n'a pas de durée connue,
et il s'arrête quand le streamer s'arrête, pas quand un compte à rebours arrive
à zéro.

Ce chantier ajoute les directs : coller le lien d'un live, et l'afficher sur les
overlays tant qu'il tourne.

## En bref

- **Trois plateformes** : TikTok, YouTube et Twitch.
- **Deux façons de l'envoyer** : le jouer tout de suite, ou l'ajouter à la board
  comme élément **LIVE**.
- **Fin** : uniquement sur un Stop, ou quand le direct se coupe tout seul. Pas
  de compte à rebours.
- **Garde-fou** : une durée maximale de sécurité (12 h proposée), pour qu'un
  direct oublié ne tourne pas indéfiniment.

## Jouer un direct tout de suite

1. On colle le lien du direct dans la zone d'envoi, comme n'importe quel lien.
2. Le serveur vérifie que le direct est bien en cours.
3. Tous les overlays affichent le flux au même moment.
4. Il reste à l'écran tant que le direct dure.
5. **Stop** coupe partout immédiatement.

Si le direct est terminé au moment de l'envoi, rien n'est joué : un message
l'indique clairement.

## Ajouter un direct à la board

Le même lien peut rejoindre la board comme n'importe quel média, mais avec un
statut **LIVE** :

- la vignette indique **LIVE** pour le distinguer des autres éléments ;
- **Lancer** démarre le direct qui est en cours à cet instant ;
- si le live est éteint au moment du lancement, rien n'est joué et un message
  l'indique — pas d'écran noir, pas de chargement sans fin ;
- l'élément reste dans la board : on peut le relancer plus tard, quand le
  streamer est de nouveau en direct.

## Ce que les overlays affichent

- Pas de compte à rebours ni de barre de progression : on ne sait pas quand ça
  se termine, et c'est voulu.
- Le direct occupe l'antenne comme une lecture normale : il passe par la file,
  on peut le stopper, rien de spécial à faire pour les personnes qui regardent.
- Si le direct se coupe côté plateforme, les overlays se vident proprement et
  l'élément repasse à « hors ligne ».
- Si un overlay se reconnecte (perte réseau, redémarrage), il reprend le direct
  en cours, sans repartir du début.

## Le garde-fou de temps

Un direct n'est jamais arrêté par une durée normale. Pour éviter un flux oublié
qui tourne toute une nuit, une limite de sécurité s'applique : au-delà de la
durée maximale (12 h proposée), le direct est coupé automatiquement et les
overlays se vident.

Le plafond est réglable côté administration, et le Stop manuel reste toujours
prioritaire.

## Ce qui ne change pas

- Les médias classiques (images, vidéos, sons, liens YouTube ou TikTok
  habituels) suivent exactement le même chemin qu'avant.
- La file de lecture, les commandes et le bouton Stop gardent leur
  comportement.
- La board, l'extension et l'overlay gardent leur fonctionnement : le direct
  est un nouveau type d'élément, à côté des autres.

## Limites

- **TikTok** est la plateforme la plus fragile : un direct peut être protégé
  (compte privé, cookies, région) et l'envoi échoue alors avec un message
  d'erreur.
- Un direct n'est **pas enregistré** : si personne ne le regarde, il n'y a rien
  à revoir. Ce n'est pas un replay.
- Le direct doit être **public** : ceux réservés aux abonnés ou aux amis ne
  sont pas lus.
- Pas de pause ni de retour en arrière : on regarde le direct tel qu'il arrive.

## Ce qui est décidé

| Sujet | Choix |
| --- | --- |
| Plateformes | TikTok, YouTube et Twitch dès la première version |
| Envoi | Lecture immédiate ou élément LIVE dans la board |
| Lancement d'un élément LIVE | Affiche le direct s'il est en cours, sinon message « live éteint » |
| Fin de lecture | Stop manuel, fin du direct, ou garde-fou de durée |
| Garde-fou | Plafond réglable, 12 h proposé par défaut |
| Archivage | Aucun enregistrement du direct |
