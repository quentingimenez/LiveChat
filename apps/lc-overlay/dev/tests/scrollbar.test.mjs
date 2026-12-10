// Barre de défilement « Atelier » : toute barre que l'overlay dessine est celle
// de l'app (fine, arrondie, tokenisée), jamais la barre native de WebView2.
//
// Le test lit le CSS, le HTML et le JS source (pas de DOM dans les tests de
// l'overlay). Ce qu'il protège :
//  - la barre vaut par défaut pour tout élément : ses règles sont des
//    pseudo-éléments nus, sans liste de conteneurs ; une zone qui défile,
//    ajoutée demain, la reçoit sans qu'on y pense (la liste oubliait la frise
//    de la timeline, la liste des guildes et le menu des réglages) ;
//  - seule une propriété standard ramène la barre native : aucune feuille ni
//    aucun script de l'overlay ne pose scrollbar-color, ni scrollbar-width
//    autre que none (la frise avait `thin`) ; aucune autre feuille ne
//    redessine la barre ;
//  - une surface peut masquer sa barre (profil de guilde, colonne d'aperçu,
//    page de détail étroite) : masquée pour les deux moteurs, jamais native ;
//  - une fenêtre qui ne charge pas app.css (l'affichage, l'identification)
//    ne défile jamais ;
//  - la géométrie du pouce et ses couleurs, des tokens des deux thèmes.
//
// Il mord : une liste de conteneurs à la place des pseudo-éléments nus, un
// scrollbar-width posé dans n'importe quelle feuille, une zone qui défile dans
// l'affichage, un token remplacé par un hex.

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import test from 'node:test';

const WEB = new URL('../../web/', import.meta.url);
const readWeb = (path) => readFileSync(new URL(path, WEB), 'utf8');
const read = (path) => readWeb(`app/${path}`);
const stripComments = (text) => text.replace(/\/\*[\s\S]*?\*\//g, '');

// Every file under web/ with one of `extensions`, as a path relative to web/.
function filesUnder(extensions, directory = '') {
  const found = [];
  for (const entry of readdirSync(new URL(directory || '.', WEB), { withFileTypes: true })) {
    const path = `${directory}${entry.name}`;
    if (entry.isDirectory()) {
      found.push(...filesUnder(extensions, `${path}/`));
    } else if (extensions.some((extension) => entry.name.endsWith(extension))) {
      found.push(path);
    }
  }
  return found;
}

// A selector list split on its commas outside parentheses.
function splitSelectors(list) {
  const parts = [];
  let depth = 0;
  let start = 0;
  for (let index = 0; index < list.length; index += 1) {
    const char = list[index];
    if (char === '(') {
      depth += 1;
    } else if (char === ')') {
      depth -= 1;
    } else if (char === ',' && depth === 0) {
      parts.push(list.slice(start, index).trim());
      start = index + 1;
    }
  }
  parts.push(list.slice(start).trim());
  return parts;
}

// Every rule of a stylesheet, @media blocks included: its selectors and its
// declarations, comments removed. @import lines are not rules.
function rulesOf(css) {
  const rules = [];
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(stripComments(css))) !== null) {
    const list = match[1]
      .replace(/@import[^;]*;/g, '')
      .replace(/\s+/g, ' ')
      .trim();
    rules.push({ selectors: splitSelectors(list), body: match[2] });
  }
  return rules;
}

// Declarations of the rule whose selector is exactly `selector`.
function declarationsOf(css, selector) {
  const found = rulesOf(css).find(({ selectors }) => selectors.join(', ') === selector);
  assert.ok(found, `règle ${selector} introuvable`);
  return found.body;
}

const css = read('styles/scrollbar.css');
const code = stripComments(css);

const SCROLLS = /overflow(?:-[xy])?\s*:[^;]*\b(?:auto|scroll)\b/;

test('la barre Atelier vaut pour tout élément, sans liste de conteneurs', () => {
  const selectors = rulesOf(css).flatMap((rule) => rule.selectors);
  assert.ok(selectors.length > 0, 'scrollbar.css doit porter des règles');
  for (const selector of selectors) {
    assert.match(
      selector,
      /^::-webkit-scrollbar(?:-[a-z]+)?(?::[a-z]+)?$/,
      `${selector} : la barre doit valoir pour tout élément, pas pour une liste`,
    );
  }
  for (const part of ['', '-track', '-thumb', '-thumb:hover', '-thumb:active', '-button', '-corner']) {
    assert.ok(selectors.includes(`::-webkit-scrollbar${part}`), `::-webkit-scrollbar${part} doit être dessiné`);
  }
});

test("la voie fait 12 px, sans fond, et le pouce suit les tokens du thème", () => {
  const bar = declarationsOf(css, '::-webkit-scrollbar');
  assert.match(bar, /width:\s*12px/);
  assert.match(bar, /height:\s*12px/);
  assert.match(bar, /background:\s*transparent/);

  const track = declarationsOf(css, '::-webkit-scrollbar-track');
  assert.match(track, /background:\s*transparent/);

  const thumb = declarationsOf(css, '::-webkit-scrollbar-thumb');
  assert.match(thumb, /background:\s*var\(--field-line\)/);
  assert.match(thumb, /border:\s*3px solid transparent/);
  assert.match(thumb, /border-radius:\s*999px/);
  assert.match(thumb, /background-clip:\s*padding-box/);
  assert.match(thumb, /min-height:\s*40px/);
  assert.match(thumb, /min-width:\s*40px/);
});

test("le pouce s'épaissit et s'éclaire au survol puis à la saisie", () => {
  const hover = declarationsOf(css, '::-webkit-scrollbar-thumb:hover');
  assert.match(hover, /background:\s*var\(--text-faint\)/);
  assert.match(hover, /background-clip:\s*padding-box/);
  assert.match(hover, /border-width:\s*2px/);

  const active = declarationsOf(css, '::-webkit-scrollbar-thumb:active');
  assert.match(active, /background:\s*var\(--text-soft\)/);
  assert.match(active, /background-clip:\s*padding-box/);
  assert.match(active, /border-width:\s*2px/);
});

test('les flèches et le coin natifs ne sont plus dessinés', () => {
  const button = declarationsOf(css, '::-webkit-scrollbar-button');
  assert.match(button, /display:\s*none/);

  const corner = declarationsOf(css, '::-webkit-scrollbar-corner');
  assert.match(corner, /background:\s*transparent/);
});

test('les couleurs restent des tokens, jamais des hex', () => {
  assert.doesNotMatch(code, /#[0-9a-f]{3,8}\b/i);
});

test("aucune feuille de l'overlay ne ramène la barre native ni ne la redessine", () => {
  const sheets = filesUnder(['.css']);
  assert.ok(sheets.includes('app/styles/montage.css'), 'les feuilles de l’app sont lues');
  assert.ok(sheets.includes('styles/overlay/base.css'), 'les feuilles de l’affichage sont lues');
  for (const sheet of sheets) {
    for (const { selectors, body } of rulesOf(readWeb(sheet))) {
      const where = `${sheet} : ${selectors.join(', ')}`;
      assert.doesNotMatch(body, /scrollbar-color\s*:/, `${where} ramènerait la barre native`);
      for (const [, value] of body.matchAll(/scrollbar-width\s*:\s*([^;]+)/g)) {
        assert.equal(value.trim(), 'none', `${where} ramènerait la barre native (scrollbar-width: ${value.trim()})`);
      }
      if (sheet !== 'app/styles/scrollbar.css' && selectors.some((selector) => selector.includes('::-webkit-scrollbar'))) {
        assert.match(body, /display:\s*none/, `${where} : seule scrollbar.css dessine la barre, les autres la masquent`);
      }
    }
  }
});

test("aucun script de l'overlay ne pose de propriété de barre", () => {
  const scripts = filesUnder(['.js', '.mjs']);
  assert.ok(scripts.includes('app/main.js'), 'les scripts de l’app sont lus');
  // An inline style, in any of its spellings: `style.scrollbarWidth =`, a
  // `{ scrollbarWidth: … }` style object, setProperty('scrollbar-width', …) or
  // CSS text. A variable that measures a bar (`const scrollbarWidth =`) is fine.
  const inline =
    /\bstyle\.scrollbar(?:Width|Color)\b|\bscrollbar(?:Width|Color)\s*:|['"`]scrollbar-(?:width|color)\b|scrollbar-(?:width|color)\s*:/;
  for (const script of scripts) {
    assert.doesNotMatch(readWeb(script), inline, `${script} ne doit pas toucher à la barre : scrollbar.css la dessine partout`);
  }
});

test('une barre masquée l’est pour les deux moteurs', () => {
  let hidden = 0;
  for (const sheet of filesUnder(['.css'])) {
    const rules = rulesOf(readWeb(sheet));
    for (const { selectors, body } of rules) {
      if (!/scrollbar-width\s*:\s*none/.test(body)) {
        continue;
      }
      for (const selector of selectors) {
        hidden += 1;
        const webkit = rules.find((rule) => rule.selectors.includes(`${selector}::-webkit-scrollbar`));
        assert.ok(webkit, `${sheet} : ${selector} masque sa barre sans ${selector}::-webkit-scrollbar`);
        assert.match(webkit.body, /display:\s*none/, `${sheet} : ${selector}::-webkit-scrollbar doit être masqué`);
      }
    }
  }
  assert.ok(hidden > 0, 'les surfaces masquées sont lues');
});

test('le profil et la colonne d’aperçu gardent leur barre masquée', () => {
  const profile = declarationsOf(read('styles/dialog.css'), '.dialog.is-profile .dialog-body');
  assert.match(profile, /scrollbar-width:\s*none/);

  const pageInfo = declarationsOf(read('styles/media-detail.css'), '.hp-page-info');
  assert.match(pageInfo, /scrollbar-width:\s*none/);
});

// The stylesheets a page loads, its @imports followed, as paths under web/.
function sheetsOfPage(page) {
  const html = readWeb(page);
  assert.doesNotMatch(html, /<style[\s>]/, `${page} : ses styles vivent dans une feuille, pas dans <style>`);
  const sheets = [];
  const visit = (path) => {
    sheets.push(path);
    for (const [, target] of readWeb(path).matchAll(/@import url\('([^']+)'\)/g)) {
      visit(new URL(target, new URL(path, WEB)).href.slice(WEB.href.length));
    }
  };
  for (const [, href] of html.matchAll(/<link rel="stylesheet" href="([^"]+)"/g)) {
    visit(new URL(href, new URL(page, WEB)).href.slice(WEB.href.length));
  }
  return sheets;
}

test("chaque fenêtre de l'overlay charge la barre ou ne défile jamais", () => {
  const pages = readdirSync(WEB).filter((name) => name.endsWith('.html'));
  assert.ok(pages.includes('board.html') && pages.includes('overlay.html'), 'les fenêtres sont lues');
  for (const page of pages) {
    const sheets = sheetsOfPage(page);
    assert.ok(sheets.length > 0, `${page} doit charger une feuille`);
    if (sheets.includes('app/styles/scrollbar.css')) {
      continue;
    }
    // A window without the bar: its document never scrolls, and nothing in it.
    let root = false;
    for (const sheet of sheets) {
      for (const { selectors, body } of rulesOf(readWeb(sheet))) {
        assert.doesNotMatch(body, SCROLLS, `${page} (${sheet} : ${selectors.join(', ')}) défilerait avec la barre native`);
        if (selectors.includes('html') && selectors.includes('body')) {
          root = /overflow:\s*hidden/.test(body);
        }
      }
    }
    assert.ok(root, `${page} : html et body doivent poser overflow: hidden`);
  }
  assert.ok(sheetsOfPage('board.html').includes('app/styles/scrollbar.css'), 'la board charge la barre');
});

test('scrollbar.css est importé avant les surcharges du thème clair', () => {
  const app = read('app.css');
  const barImport = app.indexOf("@import url('./styles/scrollbar.css');");
  const themeImport = app.indexOf("@import url('./styles/theme-light.css');");
  assert.notEqual(barImport, -1, 'app.css doit importer styles/scrollbar.css');
  assert.ok(themeImport > barImport, 'scrollbar.css doit précéder theme-light.css');
});
