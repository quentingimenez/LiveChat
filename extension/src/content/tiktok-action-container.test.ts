// Ce que ce fichier protège : le bouton LiveChat doit atterrir dans la rangée ou
// la colonne d'actions de la vidéo affichée, pas dans un parent DOM qui ne
// contient ces icônes que par descendance. Cas d'origine : un TikTok ouvert
// depuis un message privé. La visionneuse (position fixe) y est rangée dans le
// DOM sous le tiroir des messages, lui-même sous la barre latérale ; le bouton
// partait dans la barre latérale, sous la visionneuse, donc invisible.
//
// happy-dom ne fait pas de mise en page : chaque élément reçoit son rectangle.
// Ceux de la visionneuse et du fil sont ceux mesurés sur tiktok.com dans une
// fenêtre de 1835×1277 ; ceux du tiroir viennent du rapport de bug.
import { Window } from 'happy-dom';
import { describe, expect, it } from 'vitest';
import { installElementRects, type Box } from './testSupport';
import {
  getAnchorsInRoot,
  getOwnAnchors,
  pickActionContainer,
  type ActionContainerView,
} from './tiktok-action-container';

const VIEWPORT = { viewportWidth: 1835, viewportHeight: 1277 };

type HitTest = NonNullable<ActionContainerView['elementFromPoint']>;

interface Page {
  doc: Document;
  body: HTMLElement;
  /** `id` nomme l'élément dans les messages d'échec. */
  add: (parent: Element, box: Box, options?: { e2e?: string; id?: string }) => HTMLElement;
  /** `elementFromPoint` simulé : `layers` va de l'élément du dessus à celui du dessous. */
  hitTest: (layers: HTMLElement[]) => HitTest;
  /** `id` du conteneur retenu, null si aucun. `current` : conteneur qui porte déjà le bouton. */
  pick: (elementFromPoint: HitTest | null, current?: HTMLElement | null) => string | null;
}

const createPage = (): Page => {
  const win = new Window({ url: 'https://www.tiktok.com/' });
  const place = installElementRects(win);
  const doc = win.document as unknown as Document;
  const boxes = new Map<Element, Box>();

  const add: Page['add'] = (parent, box, options = {}) => {
    const node = doc.createElement('div');

    if (options.e2e) {
      node.setAttribute('data-e2e', options.e2e);
    }

    if (options.id) {
      node.id = options.id;
    }

    parent.appendChild(node);
    place(node, box);
    boxes.set(node, box);
    return node;
  };

  const contains = (element: Element, x: number, y: number): boolean => {
    const box = boxes.get(element);
    return box !== undefined && x >= box.left && x <= box.left + box.width && y >= box.top && y <= box.top + box.height;
  };

  return {
    doc,
    body: doc.body,
    add,
    hitTest: (layers) => (x, y) => layers.find((layer) => contains(layer, x, y)) ?? null,
    pick: (elementFromPoint, current = null) => {
      const picked = pickActionContainer(doc, { ...VIEWPORT, elementFromPoint, current });
      return picked ? picked.id || '(élément sans nom)' : null;
    },
  };
};

const COMMENT_TOPS = [470.5, 716.8, 821.8, 926.8, 1057.8, 1162.8];
const ACTIONS = 'conteneur-actions';
const FEED_COLUMN_ID = 'colonne-fil';

interface Viewer {
  root: HTMLElement;
  container: HTMLElement;
  row: HTMLElement;
  like: HTMLElement;
  comment: HTMLElement;
}

// Visionneuse plein écran : vidéo à gauche, panneau de 544 px à droite avec la
// rangée d'actions (480×32) dans son conteneur (480×98), puis les commentaires
// et le cœur de chacun (`comment-like-icon`).
const addViewer = (page: Page, parent: Element): Viewer => {
  const root = page.add(parent, { left: 0, top: 0, width: 1835, height: 1277 }, { id: 'visionneuse' });
  const panel = page.add(root, { left: 1291, top: 0, width: 544, height: 1277 }, { id: 'panneau' });
  const main = page.add(panel, { left: 1291, top: 195.5, width: 544, height: 98 }, { id: 'contenu' });
  const container = page.add(main, { left: 1323, top: 195.5, width: 480, height: 98 }, { id: ACTIONS });
  const row = page.add(container, { left: 1323, top: 211.5, width: 480, height: 32 }, { id: 'rangee' });
  const like = page.add(row, { left: 1323, top: 211.5, width: 32, height: 32 }, { e2e: 'browse-like-icon' });
  const comment = page.add(row, { left: 1414.4, top: 211.5, width: 32, height: 32 }, { e2e: 'browse-comment-icon' });
  const comments = page.add(panel, { left: 1291, top: 293.5, width: 544, height: 898.5 }, { id: 'commentaires' });

  for (const top of COMMENT_TOPS) {
    page.add(comments, { left: 1784.6, top, width: 14, height: 14 }, { e2e: 'comment-like-icon' });
  }

  return { root, container, row, like, comment };
};

// Fil « Pour toi » : colonne d'actions à droite de la vidéo.
const addFeed = (page: Page, column: Box, anchorWidth: number): HTMLElement[] => {
  const main = page.add(page.body, { left: 240, top: 0, width: 1595, height: 1277 }, { id: 'fil' });
  const article = page.add(main, { left: 304, top: 16, width: 1291, height: 1245 }, { id: 'article' });
  const section = page.add(article, column, { id: FEED_COLUMN_ID });

  return (
    [
      ['like-icon', 897],
      ['comment-icon', 975],
      ['share-icon', 1131],
    ] as const
  ).map(([e2e, top]) => page.add(section, { left: column.left, top, width: anchorWidth, height: 78 }, { e2e }));
};

const FEED_COLUMN: Box = { left: 1283.7, top: 829, width: 48, height: 432 };

describe('choix du conteneur d’actions TikTok', () => {
  it('visionneuse ouverte depuis un message privé : retient le conteneur de la rangée, pas le tiroir', () => {
    const page = createPage();
    // Largeur de la barre latérale non mesurée ; seule compte sa position, à
    // gauche, loin de la rangée d'actions.
    const sideNav = page.add(page.body, { left: 0, top: 0, width: 72, height: 1277 }, { id: 'barre-laterale' });
    const drawer = page.add(sideNav, { left: 72, top: 0, width: 416, height: 1277 }, { id: 'tiroir' });
    const messages = page.add(drawer, { left: 72, top: 0, width: 414, height: 1277 }, { id: 'tiroir-messages' });
    addViewer(page, messages);

    expect(page.pick(null)).toBe(ACTIONS);
  });

  it('un parent étroit qui ne contient les icônes que par descendance DOM n’est pas candidat', () => {
    const page = createPage();
    // Assez petit pour battre le bon conteneur au score si ses ancres comptaient.
    const narrowParent = page.add(page.body, { left: 0, top: 0, width: 60, height: 100 }, { id: 'parent-etroit' });
    addViewer(page, narrowParent);

    expect(page.pick(null)).toBe(ACTIONS);
  });

  it('les cœurs des commentaires ne sont pas des ancres, le bouton commentaire du fil si', () => {
    const page = createPage();
    const box: Box = { left: 0, top: 0, width: 20, height: 20 };
    const kept = ['like-icon', 'comment-icon', 'share-icon', 'browse-like-icon', 'browse-comment-icon', 'browse-share-icon'];

    for (const e2e of [...kept, 'comment-like-icon', 'comment-reply-like-icon', 'comment-share-icon']) {
      page.add(page.body, box, { e2e });
    }

    expect(getAnchorsInRoot(page.doc).map((node) => node.getAttribute('data-e2e')).sort()).toEqual([...kept].sort());
  });

  it('une liste de commentaires étroite ne bat pas la rangée d’actions', () => {
    const page = createPage();
    const panel = page.add(page.body, { left: 1291, top: 0, width: 544, height: 1277 }, { id: 'panneau' });
    const container = page.add(panel, { left: 1435, top: 195.5, width: 400, height: 98 }, { id: ACTIONS });
    page.add(container, { left: 1435, top: 211.5, width: 32, height: 32 }, { e2e: 'browse-like-icon' });
    page.add(container, { left: 1526, top: 211.5, width: 32, height: 32 }, { e2e: 'browse-comment-icon' });
    const comments = page.add(panel, { left: 1435, top: 293.5, width: 400, height: 900 }, { id: 'commentaires' });

    for (const top of COMMENT_TOPS) {
      page.add(comments, { left: 1784.6, top, width: 14, height: 14 }, { e2e: 'comment-like-icon' });
    }

    expect(page.pick(null)).toBe(ACTIONS);
  });

  it('fil recouvert par la visionneuse : sa colonne de trois ancres ne gagne pas', () => {
    const page = createPage();
    const feedAnchors = addFeed(page, FEED_COLUMN, 48);
    const viewer = addViewer(page, page.body);
    const hitTest = page.hitTest([viewer.like, viewer.comment, viewer.root, ...feedAnchors]);

    expect(page.pick(hitTest)).toBe(ACTIONS);
  });

  it('fil seul : garde sa colonne d’actions (48 px, mesure actuelle)', () => {
    const page = createPage();
    const feedAnchors = addFeed(page, FEED_COLUMN, 48);

    expect(page.pick(page.hitTest(feedAnchors))).toBe(FEED_COLUMN_ID);
    expect(page.pick(null)).toBe(FEED_COLUMN_ID);
  });

  it('fil seul : garde une colonne de 22 px dont les icônes débordent', () => {
    const page = createPage();
    // Icônes de 48 px alignées à gauche d'une colonne de 22 px : leur centre
    // tombe hors de la colonne, seul le chevauchement des rectangles les garde.
    const feedAnchors = addFeed(page, { ...FEED_COLUMN, width: 22 }, 48);

    expect(page.pick(page.hitTest(feedAnchors))).toBe(FEED_COLUMN_ID);
  });

  it('visionneuse ouverte depuis un profil : garde le conteneur de la rangée', () => {
    const page = createPage();
    const viewer = addViewer(page, page.body);

    expect(page.pick(page.hitTest([viewer.like, viewer.comment, viewer.root]))).toBe(ACTIONS);
    expect(page.pick(null)).toBe(ACTIONS);
  });

  it('une ancre recouverte sur deux (infobulle) ne fait pas passer la rangée pour recouverte', () => {
    const page = createPage();
    // Le fil sous la visionneuse : il gagnerait si la rangée comptait comme recouverte.
    const feedAnchors = addFeed(page, FEED_COLUMN, 48);
    const viewer = addViewer(page, page.body);
    const tooltip = page.add(page.body, { left: 1300, top: 200, width: 80, height: 60 }, { id: 'infobulle' });
    const hitTest = page.hitTest([tooltip, viewer.like, viewer.comment, viewer.root, ...feedAnchors]);

    expect(page.pick(hitTest)).toBe(ACTIONS);
  });

  it('modale par-dessus toute la page : le seul conteneur reste retenu, le bouton ne disparaît pas', () => {
    const page = createPage();
    const viewer = addViewer(page, page.body);
    const modal = page.add(page.body, { left: 0, top: 0, width: 1835, height: 1277 }, { id: 'modale' });

    expect(page.pick(page.hitTest([modal, viewer.like, viewer.comment, viewer.root]))).toBe(ACTIONS);
  });

  it('modale par-dessus la visionneuse et le fil : le bouton reste dans son conteneur courant', () => {
    const page = createPage();
    const feedAnchors = addFeed(page, FEED_COLUMN, 48);
    const viewer = addViewer(page, page.body);
    const modal = page.add(page.body, { left: 0, top: 0, width: 1835, height: 1277 }, { id: 'modale' });
    const hitTest = page.hitTest([modal, viewer.like, viewer.comment, viewer.root, ...feedAnchors]);

    expect(page.pick(hitTest, viewer.container)).toBe(ACTIONS);
    // Sans conteneur courant, tout étant recouvert, le score seul décide.
    expect(page.pick(hitTest, null)).toBe(FEED_COLUMN_ID);
  });

  it('un calque posé dans la rangée, par-dessus ses icônes, ne la fait pas passer pour recouverte', () => {
    const page = createPage();
    const feedAnchors = addFeed(page, FEED_COLUMN, 48);
    const viewer = addViewer(page, page.body);
    const likeLayer = page.add(viewer.row, { left: 1323, top: 211.5, width: 71.4, height: 32 });
    const commentLayer = page.add(viewer.row, { left: 1414.4, top: 211.5, width: 58.8, height: 32 });
    const hitTest = page.hitTest([likeLayer, commentLayer, viewer.like, viewer.comment, viewer.root, ...feedAnchors]);

    expect(page.pick(hitTest)).toBe(ACTIONS);
  });

  it('une ancre qui en enveloppe une autre n’est pas un conteneur', () => {
    const page = createPage();
    const column = page.add(page.body, { left: 1300, top: 400, width: 300, height: 500 }, { id: 'colonne' });
    // Nom inventé : il suffit qu'il corresponde à un sélecteur d'ancre.
    const wrapper = page.add(
      column,
      { left: 1300, top: 400, width: 48, height: 90 },
      { e2e: 'video-like-icon-wrapper', id: 'ancre-enveloppe' },
    );
    page.add(wrapper, { left: 1300, top: 400, width: 48, height: 48 }, { e2e: 'like-icon' });
    page.add(column, { left: 1300, top: 500, width: 48, height: 78 }, { e2e: 'comment-icon' });

    expect(page.pick(null)).toBe('colonne');
  });

  it('les ancres d’un conteneur sont celles affichées dans son rectangle', () => {
    const page = createPage();
    const viewer = addViewer(page, page.body);
    // Descendantes du conteneur dans le DOM, mais affichées ailleurs.
    page.add(viewer.container, { left: 100, top: 600, width: 48, height: 78 }, { e2e: 'like-icon' });
    page.add(viewer.container, { left: 100, top: 900, width: 48, height: 78 }, { e2e: 'share-icon' });

    expect(getOwnAnchors(viewer.container, VIEWPORT.viewportHeight)).toEqual([viewer.comment, viewer.like]);
  });

  it('elementFromPoint qui rend null ou un parent de l’ancre n’écarte rien', () => {
    const page = createPage();
    const viewer = addViewer(page, page.body);

    expect(page.pick(() => null)).toBe(ACTIONS);
    // Chaîne en pointer-events: none : le moteur rend un parent (jusqu'à body).
    expect(page.pick(() => page.body)).toBe(ACTIONS);
    expect(page.pick(() => viewer.root)).toBe(ACTIONS);
  });

  it('un parent de l’ancre rendu à sa place ne la recouvre pas, alors qu’il recouvre le fil', () => {
    const page = createPage();
    addFeed(page, FEED_COLUMN, 48);
    const viewer = addViewer(page, page.body);

    // La visionneuse est un parent de ses propres icônes, pas de celles du fil.
    expect(page.pick(() => viewer.root)).toBe(ACTIONS);
  });

  it('elementFromPoint qui rend un descendant de l’ancre (le dessin de l’icône) n’écarte rien', () => {
    const page = createPage();
    const viewer = addViewer(page, page.body);
    const likeGlyph = page.add(viewer.like, { left: 1329, top: 217.5, width: 20, height: 20 });
    const commentGlyph = page.add(viewer.comment, { left: 1420.4, top: 217.5, width: 20, height: 20 });

    expect(page.pick(page.hitTest([likeGlyph, commentGlyph, viewer.root]))).toBe(ACTIONS);
  });
});
