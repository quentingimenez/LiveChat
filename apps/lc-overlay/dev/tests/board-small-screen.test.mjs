// Board sur un petit écran : la fenêtre et ses vignettes suivent la place que
// l'écran offre, au lieu de garder les 1400 × 880 px pensés pour un 1440p.
//
// Ce fichier protège :
//  - la largeur par défaut des vignettes, tirée de l'écran : sur un grand
//    écran elle reste 232 px (rien ne change), sur un petit elle rétrécit
//    juste assez pour garder les cinq colonnes de la board d'origine dans la
//    fenêtre réduite que le shell ouvre (4/5 de l'écran, voir windows.rs) ;
//  - la borne basse du curseur, tirée de l'écran de la même façon : 160 px sur
//    un grand écran, et sur un petit la vignette qui garde les sept colonnes
//    que la board d'origine montre à 160 px, jamais sous 128 px ;
//  - le repli sur 232 / 160 px quand l'écran est inconnu, et la préférence du
//    curseur, qui l'emporte sur le défaut dans les bornes de l'écran ;
//  - les constantes que la page reprend du shell et des feuilles de style :
//    largeurs de la fenêtre (tauri.conf.json), part de l'écran (windows.rs),
//    rail, marges, barre de défilement et gouttière de la grille (CSS).
//
// Le nombre de colonnes est recalculé ici depuis les feuilles de style, pas
// depuis le module : c'est la grille réelle qui doit garder ses colonnes.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import * as cardSize from '../../web/app/core/board-card-size.js';

const {
  applyBoardCardWidth,
  BOARD_CARD_WIDTH_STEP,
  BOARD_CARD_WIDTH_STORAGE_KEY,
  DEFAULT_BOARD_CARD_WIDTH,
  MAX_BOARD_CARD_WIDTH,
  MIN_BOARD_CARD_WIDTH,
  initBoardCardSize,
  readBoardCardWidth,
  rememberBoardCardWidth,
} = cardSize;

const appFile = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const overlayFile = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');

// Déclarations de la règle dont le sélecteur est exactement `selector`.
function ruleOf(css, selector) {
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(css)) !== null) {
    if (match[1].replace(/\/\*[\s\S]*?\*\//g, '').trim() === selector) {
      return match[2];
    }
  }
  return null;
}

function px(declarations, property) {
  const match = new RegExp(`(?:^|[\\s;])${property}:\\s*([^;]+);`).exec(declarations);
  assert.ok(match, `missing ${property}`);
  return match[1].trim().split(/\s+/).map((value) => {
    assert.match(value, /^\d+px$/, `${property} in px`);
    return Number.parseInt(value, 10);
  });
}

// Ce que la grille réelle laisse autour d'elle et entre deux colonnes.
const baseCss = appFile('styles/base.css');
const rail = Number.parseInt(/--rail:\s*(\d+)px/.exec(baseCss)[1], 10);
const [, viewRight, , viewLeft] = px(ruleOf(baseCss, '.view'), 'padding');
const [scrollbar] = px(ruleOf(appFile('styles/scrollbar.css'), '::-webkit-scrollbar'), 'width');
const [, columnGap] = px(ruleOf(appFile('styles/board.css'), '.grid'), 'gap');
const chrome = rail + viewLeft + viewRight + scrollbar;

// Colonnes de vignettes de `card` px dans une fenêtre de `windowWidth` px.
function columns(windowWidth, card) {
  return Math.floor((windowWidth - chrome + columnGap) / (card + columnGap));
}

// La fenêtre du board telle qu'un canal la configure.
function configuredBoard(file) {
  const config = JSON.parse(overlayFile(file));
  return config.app.windows.find((window) => window.label === 'board');
}

const DESIGN_WIDTH = configuredBoard('tauri.conf.json').width;
const DEFAULT_COLUMNS = columns(DESIGN_WIDTH, DEFAULT_BOARD_CARD_WIDTH);
const DENSEST_COLUMNS = columns(DESIGN_WIDTH, MIN_BOARD_CARD_WIDTH);
const SMALLEST = 128;

// Storage minimal, comme `localStorage`.
function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    map,
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => map.set(key, String(value)),
  };
}

function fakeRoot() {
  const properties = new Map();
  return { properties, style: { setProperty: (name, value) => properties.set(name, value) } };
}

// Pose un `window` minimal (écran seulement) le temps d'un appel.
function onScreen(availWidth, run) {
  const had = Object.hasOwn(globalThis, 'window');
  const previous = globalThis.window;
  globalThis.window = { screen: { availWidth } };
  try {
    return run();
  } finally {
    if (had) {
      globalThis.window = previous;
    } else {
      delete globalThis.window;
    }
  }
}

test('la board d’origine montre cinq colonnes à 232 px, sept à 160 px', () => {
  // Le point de départ : c'est ce rendu, celui d'un 1440p, que les petits
  // écrans doivent retrouver, au défaut comme au plus serré du curseur.
  assert.equal(DESIGN_WIDTH, 1400);
  assert.equal(DEFAULT_COLUMNS, 5);
  assert.equal(DENSEST_COLUMNS, 7);
});

test('sur l’écran de 1440 px qui a montré le défaut, le défaut garde cinq colonnes', () => {
  // 2880 × 1800 à 200 % : 1440 px de large. Le shell ouvre la board en 1152 px
  // (4/5 de l'écran, windows.rs) ; à 232 px elle n'y tiendrait que sur quatre
  // colonnes, des vignettes énormes pour la place.
  assert.equal(columns(1152, DEFAULT_BOARD_CARD_WIDTH), 4, 'le défaut d’avant perd une colonne');
  assert.equal(cardSize.boardOpeningWidth(1440), 1152);
  const card = cardSize.defaultBoardCardWidth(1440);
  assert.equal(card, 192);
  assert.equal(columns(1152, card), DEFAULT_COLUMNS);
  // La plus large qui tient : un cran de plus perdrait la cinquième colonne.
  assert.equal(columns(1152, card + BOARD_CARD_WIDTH_STEP), DEFAULT_COLUMNS - 1);
});

test('sur l’écran de 1440 px, le curseur descend à 128 px : les sept colonnes de 160 px', () => {
  // Le curseur au plus serré (160 px, ce que l'utilisateur avait choisi) ne
  // laisse que cinq colonnes dans 1152 px : le plus serré de la board
  // d'origine en montre sept.
  assert.equal(columns(1152, MIN_BOARD_CARD_WIDTH), 5);
  const minimum = cardSize.minimumBoardCardWidth(1440);
  assert.equal(minimum, SMALLEST);
  assert.equal(columns(1152, minimum), DENSEST_COLUMNS);
  assert.equal(columns(1152, minimum + BOARD_CARD_WIDTH_STEP), DENSEST_COLUMNS - 1);
});

test('à chaque largeur d’écran, le défaut est la plus large vignette qui garde les cinq colonnes', () => {
  for (let screen = 1; screen <= 3840; screen += 1) {
    const opening = cardSize.boardOpeningWidth(screen);
    const card = cardSize.defaultBoardCardWidth(screen);
    assert.ok(card >= cardSize.minimumBoardCardWidth(screen) && card <= DEFAULT_BOARD_CARD_WIDTH, `${screen}: ${card}`);
    assert.equal(card % BOARD_CARD_WIDTH_STEP, 0, `${screen}: ${card} sur un cran`);
    assert.equal(columns(opening, card), DEFAULT_COLUMNS, `${screen}: ${card} px dans ${opening} px`);
    if (card < DEFAULT_BOARD_CARD_WIDTH) {
      assert.ok(
        columns(opening, card + BOARD_CARD_WIDTH_STEP) < DEFAULT_COLUMNS,
        `${screen}: ${card + BOARD_CARD_WIDTH_STEP} px tiendrait encore`,
      );
    }
  }
});

test('à chaque largeur d’écran, la borne basse garde les sept colonnes, sans passer sous 128 px', () => {
  for (let screen = 1; screen <= 3840; screen += 1) {
    const opening = cardSize.boardOpeningWidth(screen);
    const minimum = cardSize.minimumBoardCardWidth(screen);
    assert.ok(minimum >= SMALLEST && minimum <= MIN_BOARD_CARD_WIDTH, `${screen}: ${minimum}`);
    assert.equal(minimum % BOARD_CARD_WIDTH_STEP, 0, `${screen}: ${minimum} sur un cran`);
    if (minimum > SMALLEST) {
      assert.ok(columns(opening, minimum) >= DENSEST_COLUMNS, `${screen}: ${minimum} px dans ${opening} px`);
    }
    if (minimum < MIN_BOARD_CARD_WIDTH) {
      assert.ok(
        columns(opening, minimum + BOARD_CARD_WIDTH_STEP) < DENSEST_COLUMNS,
        `${screen}: ${minimum + BOARD_CARD_WIDTH_STEP} px tiendrait encore`,
      );
    }
  }
});

test('la largeur d’ouverture est celle du shell : pixel entier inférieur, jamais sous le minimum', () => {
  // Mêmes écrans que les tests de `fitted_board_size` (windows.rs).
  assert.equal(cardSize.boardOpeningWidth(1366), 1092, '4/5 de 1366 px font 1092,8 px');
  assert.equal(cardSize.boardOpeningWidth(1441), 1152);
  assert.equal(cardSize.boardOpeningWidth(1280), 1024);
  assert.equal(cardSize.boardOpeningWidth(1024), 960, 'la fenêtre ne descend pas sous 960 px');
  assert.equal(cardSize.boardOpeningWidth(800), 960);
});

test('sur un grand écran, rien ne change', () => {
  // 1440p, 4K, 1080p : la board s'ouvre dans sa taille d'origine, ses
  // vignettes gardent 232 px et le curseur sa borne de 160 px. 1750 px est le
  // premier écran dont les 4/5 contiennent 1400 px.
  for (const screen of [1750, 1920, 2560, 3840]) {
    assert.equal(cardSize.boardOpeningWidth(screen), DESIGN_WIDTH, String(screen));
    assert.equal(cardSize.defaultBoardCardWidth(screen), DEFAULT_BOARD_CARD_WIDTH, String(screen));
    assert.equal(cardSize.minimumBoardCardWidth(screen), MIN_BOARD_CARD_WIDTH, String(screen));
  }
});

test('un écran inconnu garde 232 et 160 px, un très petit écran s’arrête à 128 px', () => {
  for (const screen of [undefined, null, '', 'abc', Number.NaN, Number.POSITIVE_INFINITY, 0, -1440]) {
    assert.equal(cardSize.defaultBoardCardWidth(screen), DEFAULT_BOARD_CARD_WIDTH, String(screen));
    assert.equal(cardSize.minimumBoardCardWidth(screen), MIN_BOARD_CARD_WIDTH, String(screen));
  }
  // La fenêtre de 960 px : cinq colonnes de 152 px, la borne basse au plancher.
  assert.equal(cardSize.defaultBoardCardWidth(1024), 152);
  assert.equal(cardSize.minimumBoardCardWidth(1024), SMALLEST);
  // Sans `window` (Node, WebView dégradée) : les valeurs d'origine.
  assert.equal(cardSize.defaultBoardCardWidth(), DEFAULT_BOARD_CARD_WIDTH);
  assert.equal(cardSize.minimumBoardCardWidth(), MIN_BOARD_CARD_WIDTH);
});

test('au démarrage, sans préférence, la board prend la largeur de son écran', () => {
  const root = fakeRoot();
  const started = onScreen(1440, () => initBoardCardSize(memoryStorage(), root));
  assert.equal(started, 192);
  assert.equal(root.properties.get('--board-card-width'), '192px');
  // Une entrée illisible, un stockage absent ou qui lève : le défaut de l'écran.
  const garbage = memoryStorage({ [BOARD_CARD_WIDTH_STORAGE_KEY]: 'la taille' });
  assert.equal(onScreen(1440, () => readBoardCardWidth(garbage)), 192);
  assert.equal(onScreen(1440, () => readBoardCardWidth(null)), 192);
  const failing = {
    getItem() {
      throw new Error('storage unavailable');
    },
  };
  assert.equal(onScreen(1440, () => readBoardCardWidth(failing)), 192, 'un stockage qui lève');
});

test('la taille choisie au curseur l’emporte, dans les bornes de l’écran', () => {
  const root = fakeRoot();
  const stored = memoryStorage({ [BOARD_CARD_WIDTH_STORAGE_KEY]: '256' });
  assert.equal(onScreen(1440, () => initBoardCardSize(stored, root)), 256);
  assert.equal(root.properties.get('--board-card-width'), '256px');
  // Les 160 px déjà choisis restent 160 px : rien ne bouge sans le curseur.
  const chosen = memoryStorage({ [BOARD_CARD_WIDTH_STORAGE_KEY]: '160' });
  assert.equal(onScreen(1440, () => readBoardCardWidth(chosen)), 160);

  // Sur le petit écran, le curseur pose et garde 128 px.
  const storage = memoryStorage();
  assert.equal(onScreen(1440, () => rememberBoardCardWidth(128, storage)), 128);
  assert.equal(storage.map.get(BOARD_CARD_WIDTH_STORAGE_KEY), '128');
  assert.equal(onScreen(1440, () => readBoardCardWidth(storage)), 128);
  assert.equal(onScreen(1440, () => applyBoardCardWidth(128, fakeRoot())), 128);
  // Plus bas que la borne de l'écran : ramené à la borne.
  assert.equal(onScreen(1440, () => rememberBoardCardWidth(64, memoryStorage())), SMALLEST);
  assert.equal(onScreen(1440, () => applyBoardCardWidth(64, fakeRoot())), SMALLEST);

  // Les mêmes 128 px sur un grand écran : ramenés à sa borne de 160 px.
  assert.equal(onScreen(2560, () => readBoardCardWidth(storage)), MIN_BOARD_CARD_WIDTH);
  assert.equal(onScreen(2560, () => applyBoardCardWidth(128, fakeRoot())), MIN_BOARD_CARD_WIDTH);
  assert.equal(onScreen(2560, () => rememberBoardCardWidth(128, memoryStorage())), MIN_BOARD_CARD_WIDTH);
  // La borne haute ne change pas.
  assert.equal(onScreen(1440, () => applyBoardCardWidth(9999, fakeRoot())), MAX_BOARD_CARD_WIDTH);
});

test('le curseur prend ses bornes et son double clic de l’écran', () => {
  const board = appFile('views/board.js');
  const at = board.indexOf('function cardSizeSlider');
  assert.notEqual(at, -1);
  const slider = board.slice(at, board.indexOf('\n}\n', at));
  assert.match(slider, /min: String\(minimumBoardCardWidth\(\)\)/);
  assert.match(slider, /max: String\(MAX_BOARD_CARD_WIDTH\)/);
  assert.match(slider, /resetOnDoubleClick\(input,\s*defaultBoardCardWidth\(\)\)/);
  assert.doesNotMatch(slider, /MIN_BOARD_CARD_WIDTH|DEFAULT_BOARD_CARD_WIDTH/);
});

// Corps de la règle at qui commence exactement par `head`.
function atRule(css, head) {
  const start = css.indexOf(`${head} {`);
  assert.notEqual(start, -1, `missing ${head}`);
  let depth = 0;
  for (let index = css.indexOf('{', start); index < css.length; index += 1) {
    if (css[index] === '{') {
      depth += 1;
    } else if (css[index] === '}') {
      depth -= 1;
      if (depth === 0) {
        return css.slice(css.indexOf('{', start) + 1, index);
      }
    }
  }
  assert.fail(`unterminated ${head}`);
}

test('sous 160 px de carte, la ligne garde l’icône du type, l’auteur cède et la date reste entière', () => {
  // À 128 px, « Vidéo · Quentin · aujourd’hui » ne tient plus : la date était
  // coupée. Sous la carte de 160 px, le libellé du type ne se voit plus (son
  // icône reste, un lecteur d'écran le lit toujours) et le point qui le suit
  // disparaît.
  const css = appFile('styles/board.css');
  const body = ruleOf(css, '.card-body');
  assert.match(body, /container:\s*card-body\s*\/\s*inline-size/, 'le corps de carte se mesure lui-même');
  const [, side] = px(body, 'padding');
  const border = Number(/border:\s*(\d+)px solid/.exec(ruleOf(css, '.card'))[1]);
  const threshold = MIN_BOARD_CARD_WIDTH - 2 * border - 2 * side;
  assert.equal(threshold, 134);
  const narrow = atRule(css, `@container card-body (width < ${threshold}px)`);
  const kind = ruleOf(narrow, '.card-meta-kind');
  assert.ok(kind, 'le libellé du type a sa règle étroite');
  assert.match(kind, /position:\s*absolute/);
  assert.match(kind, /width:\s*1px/);
  assert.match(kind, /height:\s*1px/);
  assert.match(kind, /overflow:\s*hidden/);
  assert.match(kind, /clip:\s*rect\(0 0 0 0\)/);
  assert.doesNotMatch(kind, /display:\s*none/, 'masqué à l’œil seulement, pas aux lecteurs d’écran');
  assert.match(ruleOf(narrow, '.card-meta-kind + .card-meta-dot'), /display:\s*none/);
});

test('la ligne de la carte dessine le type avec l’icône de sa vignette, direct compris', async () => {
  // Sous 160 px, l'icône est tout ce qui reste du type à l'œil. La ligne
  // demandait l'icône `live`, absente de dom.js : un direct n'en montrait
  // aucune, seulement un blanc de 12 px.
  const { KIND_LABELS, kindIconName } = await import('../../web/app/core/state.js');
  const dom = appFile('core/dom.js');
  const icons = /\nconst ICONS = \{([\s\S]*?)\n\};/.exec(dom);
  assert.ok(icons, 'dom.js déclare ICONS');
  const drawn = new Set([...icons[1].matchAll(/^\s+([a-z][\w-]*):/gm)].map((match) => match[1]));
  const kinds = Object.keys(KIND_LABELS).filter((kind) => kind !== 'all');
  assert.deepEqual(kinds.sort(), ['audio', 'image', 'live', 'video']);
  for (const kind of kinds) {
    assert.ok(drawn.has(kindIconName(kind)), `${kind} → ${kindIconName(kind)}`);
  }
  assert.equal(kindIconName('live'), 'video', 'un direct se dessine comme sa vignette');
  assert.equal(kindIconName('audio'), 'audio');
  assert.equal(kindIconName('image'), 'image');

  const board = appFile('views/board.js');
  const at = board.indexOf('function cardMeta');
  const meta = board.slice(at, board.indexOf('\n}\n', at));
  assert.match(meta, /icon\(kindIconName\(kind\)\)/, 'la ligne de la carte');
  assert.match(board, /class: 'glyph' \}, icon\(kindIconName\(kind\)\)/, 'la vignette');
});

test('la page reprend la fenêtre du shell et la grille des feuilles de style', () => {
  // La page ne peut pas demander au shell la largeur d'ouverture avant son
  // premier rendu : elle la recalcule, avec les mêmes nombres.
  for (const file of ['tauri.conf.json', 'tauri.beta.conf.json']) {
    const board = configuredBoard(file);
    assert.equal(cardSize.BOARD_WINDOW_WIDTH, board.width, file);
    assert.equal(cardSize.BOARD_WINDOW_MIN_WIDTH, board.minWidth, file);
  }
  const share = /const BOARD_SCREEN_SHARE: f64 = ([0-9.]+);/.exec(overlayFile('src/windows.rs'));
  assert.ok(share, 'windows.rs déclare la part de l’écran');
  assert.equal(cardSize.BOARD_SCREEN_SHARE, Number(share[1]));
  assert.equal(cardSize.BOARD_GRID_CHROME, chrome);
  assert.equal(cardSize.BOARD_GRID_COLUMN_GAP, columnGap);
});
