// Category sidebar of the two settings pages (« Paramètres » and the guild
// « Réglages » tab). Protects:
// - one link per rendered section, in page order, named and targeted after
//   the section heading, so a new section can never be missing from it;
// - the guild page lists only the sections the user's rights show;
// - a click scrolls to the section and marks it current;
// - the scroll follows: the section under the top of the view is the current
//   one, the last one once the view is scrolled to the bottom;
// - on a wide board the list sits in the left margin, else it is a bar at the
//   top of the page;
// - the sidebar is never inside the scrolled view (#view): a sticky list
//   there made Chromium redraw the page text half a pixel off on every
//   repaint once the view sat at its fractional bottom.
//
// views/settings.js and views/guild-settings.js run for real over
// helpers/fake-editor-dom.mjs; the shell answers `settings_get` with an empty
// settings view.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, beforeEach, test } from 'node:test';

import { installFakeEditorDom } from './helpers/fake-editor-dom.mjs';

const dom = installFakeEditorDom();
after(() => dom.restore());
// The settings page measures its one-line descriptions (core/measure.js).
document.createRange = () => ({ selectNodeContents() {}, getBoundingClientRect: () => ({ width: 0 }) });
// The fake DOM's frames never run: the sidebar is updated on the next frame.
globalThis.requestAnimationFrame = (callback) => setTimeout(() => callback(0), 0);

window.__TAURI_INTERNALS__ = {
  transformCallback: () => 0,
  async invoke(command) {
    if (command === 'shortcut_conflicts_get') {
      return [];
    }
    return {};
  },
};

const {
  SETTINGS_NAV_THRESHOLD,
  SETTINGS_NAV_WIDTH,
  activeSectionIndex,
  settingsNavInMargin,
} = await import('../../web/app/core/settings-nav.js');
const { SETTINGS_BACK_GAP, SETTINGS_COLUMN_WIDTH } = await import('../../web/app/core/settings-back.js');
const { state } = await import('../../web/app/core/state.js');
const { mountSettingsNav, openSettings, section, sectionNav } = await import('../../web/app/views/settings.js');
const { renderView } = await import('../../web/app/views/view.js');

// A guild stub left by a failed test would break the rail of the next ones.
beforeEach(() => {
  state.guilds = [];
  state.activeGuildId = null;
  state.info = null;
});

for (const [tag, id] of [['nav', 'rail'], ['header', 'header']]) {
  const root = document.createElement(tag);
  root.setAttribute('id', id);
  document.body.append(root);
}
const viewRoot = document.createElement('main');
viewRoot.setAttribute('id', 'view');
document.body.append(viewRoot);

const settle = async () => {
  for (let index = 0; index < 5; index += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
};

const navHost = () => document.getElementById('settings-nav-host');
const nav = () => (navHost() ? navHost().querySelector('.settings-nav') : null);
const navList = () => nav().querySelector('.settings-nav-list');
const links = () => (nav() ? nav().querySelectorAll('.settings-nav-link') : []);
const sections = () => viewRoot.querySelectorAll('.settings-section');
const headingOf = (section) => section.querySelector('h3');
const current = () =>
  links()
    .filter((link) => link.getAttribute('aria-current') === 'true')
    .map((link) => link.textContent);

// Each section's top, relative to the view, as the browser would report it:
// the view sits below the board's header, so both are offset in the window.
const VIEW_TOP = 130;
function placeSections(tops) {
  viewRoot.getBoundingClientRect = () => ({ left: 0, top: VIEW_TOP, width: viewRoot.clientWidth, height: 480 });
  sections().forEach((section, index) => {
    section.getBoundingClientRect = () => ({ left: 0, top: VIEW_TOP + tops[index], width: 800, height: 300 });
  });
}

// ------------------------------------------------------------- pure helpers

test('the current section is the last one whose top reached the threshold', () => {
  assert.equal(activeSectionIndex({ tops: [] }), -1);
  // Nothing scrolled yet: the first section, even below the threshold.
  assert.equal(activeSectionIndex({ tops: [200, 700, 1200] }), 0);
  assert.equal(activeSectionIndex({ tops: [-900, -300, 40, 600] }), 2);
  // Exactly at the threshold counts; one pixel below does not.
  assert.equal(activeSectionIndex({ tops: [-500, SETTINGS_NAV_THRESHOLD], threshold: SETTINGS_NAV_THRESHOLD }), 1);
  assert.equal(activeSectionIndex({ tops: [-500, SETTINGS_NAV_THRESHOLD + 1], threshold: SETTINGS_NAV_THRESHOLD }), 0);
  // A short last section never reaches the top: at the bottom it is current.
  assert.equal(activeSectionIndex({ tops: [-900, -300, 40, 600], atBottom: true }), 3);
});

test('the list goes to the margin exactly when it fits there', () => {
  const threshold = SETTINGS_COLUMN_WIDTH + 2 * (SETTINGS_NAV_WIDTH + SETTINGS_BACK_GAP);
  assert.equal(settingsNavInMargin(threshold), true);
  assert.equal(settingsNavInMargin(threshold - 1), false);
  // The default 1400 × 880 board fits it, the 960 px minimum does not.
  assert.equal(settingsNavInMargin(1332), true);
  assert.equal(settingsNavInMargin(892), false);
  assert.equal(settingsNavInMargin(Number.NaN), false);
});

// ------------------------------------------------------------ device page

test('« Paramètres » lists every section, in page order', async () => {
  openSettings();
  await settle();
  const rendered = sections();
  assert.ok(rendered.length >= 10, `only ${rendered.length} sections rendered`);
  const entries = links();
  assert.equal(entries.length, rendered.length);
  rendered.forEach((section, index) => {
    const heading = headingOf(section);
    assert.equal(entries[index].textContent, heading.textContent);
    assert.equal(entries[index].getAttribute('href'), `#${heading.id}`);
  });
  assert.equal(entries[0].textContent, 'Affichage');
  assert.equal(entries.at(-1).textContent, 'À propos');
  assert.equal(nav().getAttribute('aria-label'), 'Catégories');
});

test('a click scrolls to its section and marks it current', async () => {
  openSettings();
  await settle();
  const scrolled = [];
  sections().forEach((section) => {
    section.scrollIntoView = (options) => scrolled.push([headingOf(section).textContent, options]);
  });
  let prevented = false;
  links()[2].dispatchEvent({ type: 'click', preventDefault: () => (prevented = true) });
  assert.equal(prevented, true);
  assert.equal(scrolled.length, 1);
  assert.equal(scrolled[0][0], 'Son');
  assert.equal(scrolled[0][1].block, 'start');
  assert.deepEqual(current(), ['Son']);
});

test('a picked section stays current while the page scrolls to it, until a hand scroll', async () => {
  openSettings();
  await settle();
  const count = sections().length;
  viewRoot.scrollTop = 0;
  viewRoot.scrollHeight = 10000;
  viewRoot.clientHeight = 480;
  sections().forEach((section) => {
    section.scrollIntoView = () => {};
  });
  // « À propos » is too short to reach the top: the smooth scroll stops with
  // an earlier section under the top of the view.
  const last = links().at(-1);
  last.dispatchEvent({ type: 'click', preventDefault() {} });
  viewRoot.scrollTop = 3000;
  placeSections(Array.from({ length: count }, (_, index) => index * 400 - 1000));
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), [last.textContent]);
  // The user takes the wheel: the scroll decides again.
  viewRoot.dispatchEvent({ type: 'wheel' });
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), [links()[2].textContent]);
});

test('scrolling the view moves the current section', async () => {
  openSettings();
  await settle();
  const count = sections().length;
  viewRoot.scrollTop = 0;
  viewRoot.scrollHeight = 10000;
  viewRoot.clientHeight = 480;
  // The user scrolls (wheel), then the view reports the new tops.
  viewRoot.dispatchEvent({ type: 'wheel' });
  placeSections(Array.from({ length: count }, (_, index) => index * 400 - 1000));
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  // Tops -1000, -600, -200, 200…: the third section holds the top.
  assert.deepEqual(current(), [links()[2].textContent]);

  viewRoot.scrollTop = 10000 - 480;
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), [links().at(-1).textContent]);
});

test('the list sits in the margin of a wide board and on top otherwise', async () => {
  viewRoot.clientWidth = 1332;
  openSettings();
  await settle();
  assert.equal(nav().classList.contains('is-in-margin'), true);
  assert.equal(navHost().classList.contains('is-in-margin'), true);
  assert.equal(viewRoot.querySelector('.settings').classList.contains('has-margin-nav'), true);
  viewRoot.clientWidth = 892;
  window.dispatch('resize');
  await settle();
  assert.equal(nav().classList.contains('is-in-margin'), false);
  assert.equal(navHost().classList.contains('is-in-margin'), false);
  assert.equal(viewRoot.querySelector('.settings').classList.contains('has-margin-nav'), false);
});

test('the sidebar is never inside the scrolled view', async () => {
  openSettings();
  await settle();
  assert.equal(viewRoot.querySelector('.settings-nav'), null);
  // Just before the view, in the same column: it does not scroll.
  const column = viewRoot.parentElement.children;
  assert.equal(column.indexOf(navHost()) + 1, column.indexOf(viewRoot));
  assert.equal(navHost().hidden, false);
  assert.ok(links().length >= 10, `only ${links().length} links`);
  // A page without categories leaves it empty and hidden.
  state.page = 'guild';
  state.activeGuildId = null;
  renderView();
  assert.equal(navHost().hidden, true);
  assert.equal(navHost().children.length, 0);
  // Back to a settings page: the same host, not a second one.
  openSettings();
  await settle();
  assert.equal(column.filter((node) => node.id === 'settings-nav-host').length, 1);
  assert.equal(navHost().hidden, false);
});

test('without a view, mounting and resizing do nothing', async () => {
  openSettings();
  await settle();
  viewRoot.remove();
  try {
    // An exception, here or in the frame, would fail this file.
    mountSettingsNav();
    window.dispatch('resize');
    await settle();
  } finally {
    document.body.append(viewRoot);
  }
  assert.equal(viewRoot.parentElement, document.body);
});

// The column the view sits in, and the page column inside the view, as the
// browser would report them.
function placeColumns({ pageLeft, viewTop }) {
  viewRoot.parentElement.getBoundingClientRect = () => ({ left: 72, top: 40, width: 1400, height: 880 });
  viewRoot.getBoundingClientRect = () => ({ left: 72, top: viewTop, width: viewRoot.clientWidth, height: 480 });
  viewRoot.querySelector('.settings').getBoundingClientRect = () => ({ left: pageLeft, top: viewTop + 20, width: 880, height: 3000 });
}

test('in the margin the list is placed left of the page, on whole pixels', async () => {
  viewRoot.clientWidth = 1332;
  openSettings();
  await settle();
  placeColumns({ pageLeft: 298.6, viewTop: 130.4 });
  // The page's first line is the view's top padding below the view's top.
  const computed = globalThis.getComputedStyle;
  globalThis.getComputedStyle = (node) => (node === viewRoot ? { paddingTop: '20px' } : computed(node));
  window.dispatch('resize');
  await settle();
  globalThis.getComputedStyle = computed;
  // 298.6 - 72 - 180 - 12 = 34.6; 130.4 - 40 + 20 = 110.4.
  assert.equal(navHost().style.left, '35px');
  assert.equal(navHost().style.top, '110px');
  // The class the stylesheet lays it out with.
  assert.equal(navHost().classList.contains('settings-nav-host'), true);
  // As a top bar it is laid out by the column: no position of its own.
  viewRoot.clientWidth = 892;
  window.dispatch('resize');
  await settle();
  assert.equal(navHost().style.left, '');
  assert.equal(navHost().style.top, '');
});

// ------------------------------------------------------------- guild page

function showGuildSettings(permissions) {
  state.guilds = [{ membership: { guildId: 'g1', muted: false }, name: 'Guilde' }];
  state.activeGuildId = 'g1';
  state.page = 'guild';
  state.tab = 'settings';
  state.info = { guild: { id: 'g1', name: 'Guilde', settings: {} }, permissions };
  renderView();
}

test('the guild « Réglages » lists only the sections shown to the user', async () => {
  openSettings();
  await settle();
  showGuildSettings({});
  assert.deepEqual(
    links().map((link) => link.textContent),
    ['Affichage', 'Son'],
  );
  // The sections are the page's own children, not a stringified list.
  const page = viewRoot.querySelector('.settings');
  assert.equal(page.children.filter((child) => child.classList && child.classList.contains('settings-section')).length, 2);
  assert.doesNotMatch(page.textContent, /\[object /);
  showGuildSettings({ purgeGuild: true });
  assert.deepEqual(
    links().map((link) => link.textContent),
    ['Affichage', 'Son', 'Zone de danger'],
  );
  showGuildSettings({ manageSettings: true });
  assert.deepEqual(
    links().map((link) => link.textContent),
    ['Affichage', 'Son', 'Serveur', 'Board'],
  );
  // The rail of the tests below draws no stub guild.
  state.guilds = [];
  state.activeGuildId = null;
  state.info = null;
});

// --------------------------------------------------------------------- CSS

function declarationsOf(css, selector) {
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(css)) !== null) {
    const selectors = match[1]
      .replace(/\/\*[\s\S]*?\*\//g, '')
      .split(',')
      .map((part) => part.trim());
    if (selectors.includes(selector)) {
      return match[2];
    }
  }
  assert.fail(`règle ${selector} introuvable`);
}

const settingsCss = () => readFileSync(new URL('../../web/app/styles/settings.css', import.meta.url), 'utf8');

test('the margin column keeps the width the placement is computed with', () => {
  const column = declarationsOf(settingsCss(), '.settings-nav-host.is-in-margin');
  assert.match(column, new RegExp(`width:\\s*${SETTINGS_NAV_WIDTH}px`));
  assert.match(column, /position:\s*absolute/);
  // Placed against the board's main column, which the view fills.
  const base = readFileSync(new URL('../../web/app/styles/base.css', import.meta.url), 'utf8');
  assert.match(declarationsOf(base, '.main'), /position:\s*relative/);
});

test('nothing of the sidebar sticks', () => {
  // A sticky box is what made the page text shake: out of the view, the
  // sidebar has no reason to stick.
  const rule = /([^{}]+)\{([^{}]*)\}/g;
  let match;
  while ((match = rule.exec(settingsCss())) !== null) {
    if (match[1].includes('settings-nav')) {
      assert.doesNotMatch(match[2], /position:\s*sticky/, match[1].trim());
    }
  }
});

// ------------------------------------------------------------ edge cases

test('only the nodes built by section() get a link', () => {
  const own = section('Ma catégorie', 'texte');
  const foreign = document.createElement('section');
  foreign.className = 'settings-section';
  const loading = document.createElement('p');
  const built = sectionNav([null, loading, [foreign, [own]]]);
  const entries = built.querySelectorAll('.settings-nav-link');
  assert.deepEqual(entries.map((link) => link.textContent), ['Ma catégorie']);
  // The links sit in the list the CSS lays out.
  const list = built.querySelector('.settings-nav-list');
  assert.equal(list.children.filter((child) => child.classList.contains('settings-nav-link')).length, 1);
});

test('at the top of the page the first section is current', async () => {
  openSettings();
  await settle();
  const count = sections().length;
  viewRoot.dispatchEvent({ type: 'wheel' });
  viewRoot.scrollTop = 0;
  // A page too short to scroll is also « at the bottom »: still the first.
  viewRoot.scrollHeight = 480;
  viewRoot.clientHeight = 480;
  placeSections(Array.from({ length: count }, (_, index) => index * 400 + 20));
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), ['Affichage']);
});

test('the bottom is reached exactly when the view cannot scroll further', async () => {
  openSettings();
  await settle();
  const count = sections().length;
  viewRoot.dispatchEvent({ type: 'wheel' });
  viewRoot.scrollHeight = 10000;
  viewRoot.clientHeight = 480;
  placeSections(Array.from({ length: count }, (_, index) => index * 400 - 1000));
  // Three pixels short of the bottom: the scroll position decides.
  viewRoot.scrollTop = 10000 - 480 - 3;
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), [links()[2].textContent]);
  // Two pixels short counts as the bottom (fractional scroll positions).
  viewRoot.scrollTop = 10000 - 480 - 2;
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), [links().at(-1).textContent]);
});

test('each kind of hand scroll releases a picked section', async () => {
  for (const type of ['wheel', 'touchstart', 'pointerdown', 'keydown']) {
    openSettings();
    await settle();
    const count = sections().length;
    viewRoot.scrollTop = 3000;
    viewRoot.scrollHeight = 10000;
    viewRoot.clientHeight = 480;
    sections().forEach((node) => {
      node.scrollIntoView = () => {};
    });
    links().at(-1).dispatchEvent({ type: 'click', preventDefault() {} });
    placeSections(Array.from({ length: count }, (_, index) => index * 400 - 1000));
    viewRoot.dispatchEvent({ type });
    viewRoot.dispatchEvent({ type: 'scroll' });
    await settle();
    assert.deepEqual(current(), [links()[2].textContent], type);
  }
});

test('a scroll on a page without the sidebar changes nothing', async () => {
  openSettings();
  await settle();
  viewRoot.replaceChildren(document.createElement('div'));
  const marked = current();
  viewRoot.dispatchEvent({ type: 'scroll' });
  // An exception in the frame would fail this file.
  await settle();
  assert.equal(viewRoot.querySelector('.settings'), null);
  assert.deepEqual(current(), marked);
});

test('the scroll is instant when the system asks for reduced motion', async () => {
  for (const [reduced, behavior] of [[false, 'smooth'], [true, 'auto']]) {
    window.matchMedia = (query) => ({ matches: reduced && query === '(prefers-reduced-motion: reduce)' });
    openSettings();
    await settle();
    let options = null;
    sections()[1].scrollIntoView = (given) => {
      options = given;
    };
    links()[1].dispatchEvent({ type: 'click', preventDefault() {} });
    assert.equal(options.behavior, behavior);
  }
});

test('the tops are read relative to the view, and foreign sections are skipped', async () => {
  openSettings();
  await settle();
  const count = sections().length;
  viewRoot.dispatchEvent({ type: 'wheel' });
  viewRoot.scrollTop = 600;
  viewRoot.scrollHeight = 10000;
  viewRoot.clientHeight = 480;
  // The second section is 50 px under the top of the view: it is current,
  // although it sits 180 px under the top of the window.
  placeSections(Array.from({ length: count }, (_, index) => index * 400 - 350));
  // A section another module drew by hand is not a category.
  const foreign = document.createElement('section');
  foreign.className = 'settings-section';
  foreign.getBoundingClientRect = () => ({ left: 0, top: VIEW_TOP + 10, width: 800, height: 300 });
  viewRoot.querySelector('.settings').append(foreign);
  viewRoot.dispatchEvent({ type: 'scroll' });
  await settle();
  assert.deepEqual(current(), [links()[1].textContent]);
});

// ------------------------------------------------------------ « Retour »

test('« Retour » heads the sidebar of « Paramètres » and leaves the page', async () => {
  openSettings();
  await settle();
  const list = navList();
  const back = list.children[0];
  assert.equal(back.classList.contains('settings-nav-back'), true);
  assert.match(back.textContent, /Retour/);
  // The categories follow it, unchanged.
  assert.equal(links()[0].textContent, 'Affichage');
  back.click();
  assert.equal(state.page, 'guild');
});

test('the guild « Réglages » sidebar has no « Retour »', async () => {
  openSettings();
  await settle();
  state.guilds = [{ membership: { guildId: 'g1', muted: false }, name: 'Guilde' }];
  state.activeGuildId = 'g1';
  state.page = 'guild';
  state.tab = 'settings';
  state.info = { guild: { id: 'g1', name: 'Guilde', settings: {} }, permissions: {} };
  renderView();
  assert.ok(links().length > 0);
  assert.equal(navList().querySelector('.settings-nav-back'), null);
  state.guilds = [];
  state.activeGuildId = null;
  state.info = null;
});

test('a burst of scrolls updates the sidebar once per frame', async () => {
  openSettings();
  await settle();
  const raf = globalThis.requestAnimationFrame;
  let frames = 0;
  globalThis.requestAnimationFrame = (callback) => {
    frames += 1;
    return raf(callback);
  };
  try {
    for (let i = 0; i < 5; i += 1) {
      viewRoot.dispatchEvent({ type: 'scroll' });
    }
    await settle();
  } finally {
    globalThis.requestAnimationFrame = raf;
  }
  assert.equal(frames, 1);
});

test('re-opening the page does not listen to the view twice', async () => {
  openSettings();
  await settle();
  const count = (type) => (viewRoot.listeners.get(type) || []).length;
  const before = { scroll: count('scroll'), wheel: count('wheel') };
  openSettings();
  openSettings();
  await settle();
  assert.deepEqual({ scroll: count('scroll'), wheel: count('wheel') }, before);
});

test('scrolling never moves the sidebar', async () => {
  // Regressions: the list was once lifted by `nav.offsetTop - head.offsetTop`
  // (a stuck sticky element reports an offsetTop that grows with the scroll),
  // then stuck inside the view. Out of the view, a scroll has nothing to move.
  viewRoot.clientWidth = 1332;
  openSettings();
  await settle();
  placeColumns({ pageLeft: 298, viewTop: 130 });
  window.dispatch('resize');
  await settle();
  const placed = [navHost().style.left, navHost().style.top];
  for (const viewTop of [98, 700, 4000]) {
    placeColumns({ pageLeft: 298 + viewTop, viewTop });
    viewRoot.dispatchEvent({ type: 'scroll' });
    await settle();
    assert.equal(nav().classList.contains('is-in-margin'), true);
    assert.deepEqual([navHost().style.left, navHost().style.top], placed, `viewTop ${viewTop}`);
  }
});

test('only one « Retour » shows: in the sidebar in the margin, above the title otherwise', () => {
  const css = settingsCss();
  assert.match(declarationsOf(css, '.settings-nav-head'), /display:\s*none/);
  assert.match(declarationsOf(css, '.settings-nav.is-in-margin .settings-nav-head'), /display:\s*flex/);
  assert.match(declarationsOf(css, '.settings.has-margin-nav > .settings-back'), /display:\s*none/);
});

// ------------------------------------------- page head kept in the sidebar

const SAVE_NOTE = 'Paramètres sauvegardés automatiquement';

test('the save note closes the sidebar of « Paramètres »', async () => {
  openSettings();
  await settle();
  const list = navList();
  const foot = list.children.at(-1);
  assert.equal(foot.classList.contains('settings-nav-foot'), true);
  assert.equal(foot.textContent, SAVE_NOTE);
  // The categories stay between « Retour » and the note.
  assert.equal(links().at(-1).textContent, 'À propos');
});

test('the guild sidebar starts with the device settings and ends with the save note', async () => {
  openSettings();
  await settle();
  // The click repaints the rail: the guild needs what a tile reads.
  state.guilds = [{ membership: { guildId: 'g1', muted: false }, name: 'Guilde', connection: { status: 'connected' } }];
  state.activeGuildId = 'g1';
  state.page = 'guild';
  state.tab = 'settings';
  state.info = { guild: { id: 'g1', name: 'Guilde', settings: {} }, permissions: {} };
  renderView();
  const list = navList();
  const head = list.children[0];
  assert.equal(head.classList.contains('settings-nav-head'), true);
  assert.equal(head.classList.contains('settings-nav-back'), false);
  // Short enough for one line of the 180 px column; the full name is the tooltip.
  assert.equal(head.textContent, 'Paramètres généraux');
  assert.equal(head.getAttribute('title'), 'Paramètres de cet appareil');
  assert.equal(list.children.at(-1).textContent, SAVE_NOTE);
  head.click();
  assert.equal(state.page, 'settings');
  state.guilds = [];
  state.activeGuildId = null;
  state.info = null;
});

test('in the margin the page head drops what the sidebar shows', () => {
  const css = settingsCss();
  assert.match(declarationsOf(css, '.settings-nav-foot'), /display:\s*none/);
  assert.match(declarationsOf(css, '.settings-nav.is-in-margin .settings-nav-foot'), /display:\s*flex/);
  assert.match(declarationsOf(css, '.settings.has-margin-nav > .settings-head > .settings-tag'), /display:\s*none/);
  assert.match(declarationsOf(css, '.settings.has-margin-nav > .settings-head > .settings-device-link'), /display:\s*none/);
});

test('the sidebar head stays on one line', () => {
  const css = readFileSync(new URL('../../web/app/styles/settings.css', import.meta.url), 'utf8');
  const head = declarationsOf(css, '.settings-nav.is-in-margin .settings-nav-head');
  assert.match(head, /white-space:\s*nowrap/);
  assert.match(declarationsOf(css, '.settings-nav-head-label'), /text-overflow:\s*ellipsis/);
});

// --------------------------------------------------------------- wording

test('the guild « Réglages » does not repeat its own context', async () => {
  // The page is the guild's, and only the « Serveur » section reaches beyond
  // this device (its lead says so): titles, labels and buttons say what they
  // are, not « de la guilde » or « sur cet appareil » again.
  openSettings();
  await settle();
  state.guilds = [{ membership: { guildId: 'g1', muted: false }, name: 'Guilde', connection: { status: 'connected' } }];
  state.activeGuildId = 'g1';
  state.page = 'guild';
  state.tab = 'settings';
  state.info = {
    guild: { id: 'g1', name: 'Guilde', settings: {} },
    permissions: { manageSettings: true, purgeGuild: true },
  };
  renderView();
  const page = viewRoot.querySelector('.settings');
  const named = [
    ...page.querySelectorAll('h3'),
    ...page.querySelectorAll('label'),
    ...page.querySelectorAll('.settings-label'),
    ...page.querySelectorAll('button'),
  ]
    .map((node) => node.textContent.trim())
    .filter(Boolean);
  assert.ok(named.length > 10, `only ${named.length} names read`);
  for (const text of named) {
    assert.doesNotMatch(text, /sur cet appareil|de la guilde/, text);
  }
  assert.deepEqual(
    page.querySelectorAll('h3.settings-title').map((node) => node.textContent),
    ['Affichage', 'Son', 'Serveur', 'Board', 'Zone de danger'],
  );
  state.guilds = [];
  state.activeGuildId = null;
  state.info = null;
});

test('the focus ring of the sidebar items is drawn inside them', () => {
  // The column clips what overflows it (no horizontal scrollbar, contained
  // paint): a ring drawn outside the full-width items lost its sides.
  const css = readFileSync(new URL('../../web/app/styles/settings.css', import.meta.url), 'utf8');
  for (const item of ['.settings-nav-link:focus-visible', '.settings-nav-head:focus-visible']) {
    assert.match(declarationsOf(css, item), /outline-offset:\s*-2px/, item);
  }
});
