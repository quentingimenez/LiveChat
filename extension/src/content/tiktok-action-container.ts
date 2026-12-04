// Choix du conteneur d'actions TikTok (la rangée ou la colonne J'aime /
// Commentaire / Partage) dans lequel le bouton LiveChat est injecté.
//
// Module sans état et sans accès aux globales : le document et la géométrie de
// la fenêtre sont passés en paramètre, ce qui permet de le tester avec un
// rectangle par élément.

const ACTION_ANCHOR_SELECTORS = [
  '[data-e2e="browse-share-icon"]',
  '[data-e2e="share-icon"]',
  '[data-e2e*="share-icon"]',
  '[data-e2e="browse-comment-icon"]',
  '[data-e2e="comment-icon"]',
  '[data-e2e*="comment-icon"]',
  '[data-e2e="browse-like-icon"]',
  '[data-e2e="like-icon"]',
  '[data-e2e*="like-icon"]',
] as const;

export interface ActionContainerView {
  viewportWidth: number;
  viewportHeight: number;
  /** `document.elementFromPoint`, ou null quand le moteur ne le fournit pas. */
  elementFromPoint: ((x: number, y: number) => Element | null) | null;
  /** Conteneur qui porte déjà le bouton, s'il est encore dans le document. */
  current: HTMLElement | null;
}

// Les icônes d'une ligne de commentaire (`comment-like-icon`, le cœur de chaque
// commentaire…) correspondent aux sélecteurs ci-dessus sans être des actions de
// la vidéo. `comment-icon` est le bouton Commentaire du fil : il reste une ancre.
const isCommentRowIcon = (node: Element): boolean => {
  const marker = node.getAttribute('data-e2e') ?? '';
  return marker.startsWith('comment-') && marker !== 'comment-icon';
};

const isRectInViewport = (rect: DOMRect, viewportHeight: number): boolean =>
  rect.width >= 8 && rect.height >= 8 && rect.bottom > 0 && rect.top < viewportHeight;

export const isElementInViewport = (element: HTMLElement, viewportHeight: number): boolean =>
  isRectInViewport(element.getBoundingClientRect(), viewportHeight);

export const getAnchorsInRoot = (root: ParentNode): HTMLElement[] => {
  const seen = new Set<HTMLElement>();
  const anchors: HTMLElement[] = [];

  for (const selector of ACTION_ANCHOR_SELECTORS) {
    for (const node of Array.from(root.querySelectorAll<HTMLElement>(selector))) {
      if (seen.has(node) || isCommentRowIcon(node)) {
        continue;
      }

      seen.add(node);
      anchors.push(node);
    }
  }

  return anchors;
};

const scoreContainer = (rect: DOMRect, anchorCount: number, viewportWidth: number): number => {
  const rightBias = rect.left > viewportWidth * 0.52 ? 1 : 0;
  const sizePenalty = rect.width * rect.height;
  return anchorCount * 100_000 + rightBias * 10_000 - sizePenalty;
};

// Chevauchement plutôt que « centre dans le rectangle » : une colonne d'actions
// peut être plus étroite que ses icônes (22 px pour des icônes de 48 px), dont
// le centre tombe alors hors de la colonne.
const rectsOverlap = (a: DOMRect, b: DOMRect): boolean =>
  a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;

interface VisibleAnchor {
  element: HTMLElement;
  rect: DOMRect;
}

const toVisibleAnchors = (root: ParentNode, viewportHeight: number): VisibleAnchor[] =>
  getAnchorsInRoot(root)
    .map((element) => ({ element, rect: element.getBoundingClientRect() }))
    .filter(({ rect }) => isRectInViewport(rect, viewportHeight));

// Une ancre n'appartient à un conteneur que si elle est dans son rectangle :
// une visionneuse en position fixe peut être rangée dans le DOM sous un parent
// étroit situé ailleurs (le tiroir des messages), qui la contient sans
// l'afficher.
const ownAnchorsOf = (container: HTMLElement, containerRect: DOMRect, anchors: VisibleAnchor[]): VisibleAnchor[] =>
  anchors.filter(
    ({ element, rect }) => element !== container && container.contains(element) && rectsOverlap(rect, containerRect),
  );

/** Ancres d'action visibles affichées dans le rectangle du conteneur. */
export const getOwnAnchors = (container: HTMLElement, viewportHeight: number): HTMLElement[] =>
  ownAnchorsOf(container, container.getBoundingClientRect(), toVisibleAnchors(container, viewportHeight)).map(
    ({ element }) => element,
  );

/**
 * Retient le conteneur étroit qui regroupe le plus d'ancres d'action à l'écran.
 *
 * Un conteneur est « recouvert » quand, au centre de chacune de ses ancres, le
 * moteur rend un élément étranger : ni dans le conteneur, ni parent de l'ancre
 * (chaîne en `pointer-events: none`). C'est le fil resté sous la visionneuse.
 * Une seule ancre recouverte (infobulle au survol) ne suffit pas, et sans
 * réponse du moteur (pas d'`elementFromPoint`, ou null : centre hors écran,
 * happy-dom) l'ancre est réputée visible.
 *
 * Un conteneur recouvert ne bat jamais un conteneur visible. Quand tout est
 * recouvert (fenêtre modale par-dessus la page, dont la modale de composition
 * LiveChat), le bouton ne doit ni disparaître ni changer de place : le
 * conteneur courant est gardé, sinon le meilleur score.
 */
export const pickActionContainer = (doc: Document, view: ActionContainerView): HTMLElement | null => {
  const anchors = toVisibleAnchors(doc, view.viewportHeight);

  if (anchors.length === 0) {
    return null;
  }

  const hits = new Map<HTMLElement, Element | null>();
  const hitAt = ({ element, rect }: VisibleAnchor): Element | null => {
    let hit = hits.get(element);

    if (hit === undefined) {
      hit = view.elementFromPoint?.(rect.left + rect.width / 2, rect.top + rect.height / 2) ?? null;
      hits.set(element, hit);
    }

    return hit;
  };

  const isCovered = (container: HTMLElement, ownAnchors: VisibleAnchor[]): boolean =>
    ownAnchors.every((anchor) => {
      const hit = hitAt(anchor);
      return hit !== null && !container.contains(hit) && !hit.contains(anchor.element);
    });

  const visited = new Set<HTMLElement>();
  let bestShown: HTMLElement | null = null;
  let bestShownScore = Number.NEGATIVE_INFINITY;
  let bestCovered: HTMLElement | null = null;
  let bestCoveredScore = Number.NEGATIVE_INFINITY;
  let currentIsCandidate = false;

  for (const anchor of anchors) {
    let node: HTMLElement | null = anchor.element;

    while (node && node !== doc.body) {
      const candidate: HTMLElement = node;
      node = candidate.parentElement;

      if (visited.has(candidate)) {
        continue;
      }

      visited.add(candidate);
      const rect = candidate.getBoundingClientRect();

      // La colonne d'actions TikTok est étroite : 22 px sur le fil, 29 px sur
      // la page vidéo (48 px sur le fil mesuré en décembre 2026). Un seuil à
      // 40 px écartait la bonne colonne et retombait sur la rangée qui l'englobe
      // (le bouton finissait à côté des icônes) ; les libellés des boutons ne
      // font qu'une vingtaine de pixels de large.
      if (rect.width < 16 || rect.height < 80 || rect.width > 480 || rect.height > view.viewportHeight) {
        continue;
      }

      const ownAnchors = ownAnchorsOf(candidate, rect, anchors);

      if (ownAnchors.length < 2) {
        continue;
      }

      const score = scoreContainer(rect, ownAnchors.length, view.viewportWidth);

      if (!isCovered(candidate, ownAnchors)) {
        if (score > bestShownScore) {
          bestShown = candidate;
          bestShownScore = score;
        }
      } else {
        currentIsCandidate = currentIsCandidate || candidate === view.current;

        if (score > bestCoveredScore) {
          bestCovered = candidate;
          bestCoveredScore = score;
        }
      }
    }
  }

  if (bestShown) {
    return bestShown;
  }

  return currentIsCandidate ? view.current : bestCovered;
};
