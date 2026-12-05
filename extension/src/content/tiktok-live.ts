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

// Les pages de LIVE n'ont pas la colonne d'actions du fil. Deux endroits y
// accueillent le bouton (DOM relevé en décembre 2026) :
// - la page d'un LIVE : l'en-tête posé sur le lecteur, après le bouton Partager ;
// - la découverte `/live` : la carte du LIVE mis en avant.
const ROOM_SHARE_SELECTOR = '[data-e2e="live-header-container"] [data-e2e="room-header-share-btn"]';
const DISCOVER_CARD_SELECTOR = '[data-e2e="discover-list-live-card"]';

/** `after` : voisin après lequel se ranger ; null pour se poser en fin de `host`. */
export interface LivePagePlacement {
  host: Element;
  after: Element | null;
}

/** Carte de la découverte des LIVE qui contient l'élément. */
export const findDiscoverLiveCard = (element: Element): Element | null => element.closest(DISCOVER_CARD_SELECTOR);

/**
 * LIVE d'une carte de la découverte : son lien recouvre le lecteur sans
 * l'envelopper, donc le premier lien `/@compte/live` de la carte fait foi.
 */
export const findLiveUrlInDiscoverCard = (card: Element, base: string): string | null => {
  for (const link of Array.from(card.querySelectorAll('a[href]'))) {
    const liveUrl = normalizeTikTokLiveUrl(link.getAttribute('href') as string, base);

    if (liveUrl) {
      return liveUrl;
    }
  }

  return null;
};

/** Endroit où poser le bouton sur une page de LIVE, ou null ailleurs. */
export const findLivePagePlacement = (doc: Document, activeVideo: Element | null): LivePagePlacement | null => {
  // Le bouton Partager est seul dans son enveloppe : on se range après elle,
  // dans la rangée de l'en-tête.
  const shareWrapper = doc.querySelector(ROOM_SHARE_SELECTOR)?.parentElement;

  if (shareWrapper?.parentElement) {
    return { host: shareWrapper.parentElement, after: shareWrapper };
  }

  const card = activeVideo ? findDiscoverLiveCard(activeVideo) : null;
  return card ? { host: card, after: null } : null;
};
