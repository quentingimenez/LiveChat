// Reconnaît une carte de LIVE dans le fil TikTok.
//
// Module sans état et sans accès aux globales, comme tiktok-action-container.
//
// Une carte de LIVE n'a ni identifiant de vidéo ni lien `/video/` : son lecteur
// est enveloppé dans un lien `/@compte/live`. Ce lien autour du lecteur est le
// critère : l'avatar d'une vidéo ordinaire pointe lui aussi vers `/@compte/live`
// quand son auteur est en direct, sans que la carte soit un LIVE.

import { normalizeTikTokLiveUrl } from '../lib/url';

const CARD_SELECTOR = 'article, [data-e2e="recommend-list-item-container"]';

/** Carte du fil qui contient l'élément, ou null hors du fil. */
export const findTikTokCard = (element: Element): Element | null => element.closest(CARD_SELECTOR);

/** Adresse canonique du LIVE joué par la carte, ou null si elle joue autre chose. */
export const findLiveUrlInCard = (card: Element, base: string): string | null => {
  for (const video of Array.from(card.querySelectorAll('video'))) {
    const link = video.closest('a[href]');

    if (!link || !card.contains(link)) {
      continue;
    }

    // Le sélecteur garantit l'attribut.
    const liveUrl = normalizeTikTokLiveUrl(link.getAttribute('href') as string, base);

    if (liveUrl) {
      return liveUrl;
    }
  }

  return null;
};
