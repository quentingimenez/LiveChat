// Board card size: the width of the grid track the cards are laid on.
//
// A display preference of this machine, like the theme: it lives in the
// WebView's localStorage and is painted as the `--board-card-width` custom
// property on <html>, which `styles/board.css` reads for the grid track. The
// width is remembered across restarts but never leaves the machine — the shell
// config and the stream know nothing about it.
//
// One width for every card, whatever the media's own shape: the slider only
// moves that width, the rest of the card (16 / 10 thumbnail, two-line title,
// meta line) follows the CSS. Resizing the window still only changes how many
// columns fit, never the size of a card.
//
// The default width and the slider's lower bound come from the screen, never
// from the window. On a screen large enough for the 1400 px board they are
// 232 and 160 px. On a smaller one the shell opens a smaller window (four
// fifths of the screen) and both follow it, in columns: the default keeps the
// five columns the 1400 px board shows at 232 px, the lower bound the seven it
// shows at 160 px (`defaultBoardCardWidth`, `minimumBoardCardWidth`). A stored
// preference wins over the default, inside the bounds of the screen.
//
// No import: this module also loads under Node for its unit tests.

export const BOARD_CARD_WIDTH_PROPERTY = '--board-card-width';
export const BOARD_CARD_WIDTH_STORAGE_KEY = 'livechat.board.card-width';

// The width of the V1 grid: on a large screen, a board without a stored
// preference keeps exactly the size it had before the slider.
export const DEFAULT_BOARD_CARD_WIDTH = 232;

// Bounds of the slider on a large screen. 160 px still holds the kind, author
// and date meta line; 320 px is the widest card that keeps two readable
// columns on a 960 px board.
export const MIN_BOARD_CARD_WIDTH = 160;
export const MAX_BOARD_CARD_WIDTH = 320;

// The lowest the slider goes on a small screen: a 104 px card body still
// holds a two-line title of a dozen characters per line, and the meta line
// keeps its kind icon and its date (the author gives way first).
export const SMALLEST_BOARD_CARD_WIDTH = 128;

// One step every 8 px: the 16 / 10 thumbnail grows by 5 px in height, small
// enough to feel continuous and large enough to land on whole pixels.
export const BOARD_CARD_WIDTH_STEP = 8;

// The board window the shell opens: 1400 px wide (`board` in tauri.conf.json),
// or four fifths of a screen too small for it (`BOARD_SCREEN_SHARE` in
// src/windows.rs), never narrower than its 960 px minimum. The page cannot ask
// the shell before its first render, so it works that width out again from
// the same numbers.
export const BOARD_WINDOW_WIDTH = 1400;
export const BOARD_WINDOW_MIN_WIDTH = 960;
export const BOARD_SCREEN_SHARE = 0.8;

// Room the board view keeps beside the grid: the rail (68 px), the view's
// padding (24 + 12 px) and its scrollbar gutter (12 px); then the gap between
// two columns. See base.css, scrollbar.css and `.grid` in board.css.
export const BOARD_GRID_CHROME = 116;
export const BOARD_GRID_COLUMN_GAP = 18;

// Room for the cards and their gaps in a board window `windowWidth` px wide,
// counting one gap more than there are between the columns.
function gridRoom(windowWidth) {
  return windowWidth - BOARD_GRID_CHROME + BOARD_GRID_COLUMN_GAP;
}

// Columns of `cardWidth` px cards the 1400 px board shows: five at 232 px,
// seven at 160 px. A smaller screen keeps them.
function designColumns(cardWidth) {
  return Math.floor(gridRoom(BOARD_WINDOW_WIDTH) / (cardWidth + BOARD_GRID_COLUMN_GAP));
}

const DEFAULT_COLUMNS = designColumns(DEFAULT_BOARD_CARD_WIDTH);
const DENSEST_COLUMNS = designColumns(MIN_BOARD_CARD_WIDTH);

// Width of the board window the shell opens on a screen `screenWidth` px wide
// (CSS pixels of its work area).
export function boardOpeningWidth(screenWidth) {
  const share = Math.min(BOARD_WINDOW_WIDTH, Math.floor(screenWidth * BOARD_SCREEN_SHARE));
  return Math.max(BOARD_WINDOW_MIN_WIDTH, share);
}

// Width of the work area of the window's screen, `null` when the page cannot
// tell (Node, degraded WebView).
function screenWidthNow() {
  try {
    return typeof window === 'undefined' ? null : (window.screen?.availWidth ?? null);
  } catch {
    return null;
  }
}

// A screen width the page can use, or `null` for an unknown screen.
function knownScreen(screenWidth) {
  const screen = finiteNumber(screenWidth);
  return screen === null || screen <= 0 ? null : screen;
}

// The widest step that still lays `columns` cards side by side in the window
// the shell opens on that screen.
function widestCardFor(columns, screen) {
  const fits = gridRoom(boardOpeningWidth(screen)) / columns - BOARD_GRID_COLUMN_GAP;
  return Math.floor(fits / BOARD_CARD_WIDTH_STEP) * BOARD_CARD_WIDTH_STEP;
}

// The slider's lower bound on a screen `screenWidth` px wide: the widest card
// that keeps the seven columns of the 1400 px board at 160 px, never above
// 160 px nor below 128 px. An unknown screen keeps 160 px.
export function minimumBoardCardWidth(screenWidth = screenWidthNow()) {
  const screen = knownScreen(screenWidth);
  if (screen === null) {
    return MIN_BOARD_CARD_WIDTH;
  }
  const widest = widestCardFor(DENSEST_COLUMNS, screen);
  return Math.min(MIN_BOARD_CARD_WIDTH, Math.max(SMALLEST_BOARD_CARD_WIDTH, widest));
}

// Default width on a screen `screenWidth` px wide: the widest card that keeps
// the five columns of the 1400 px board at 232 px, never above 232 px. Five
// columns are always wider than the seven of the lower bound (152 px in the
// 960 px window), so the default never falls below it. An unknown screen keeps
// 232 px.
export function defaultBoardCardWidth(screenWidth = screenWidthNow()) {
  const screen = knownScreen(screenWidth);
  if (screen === null) {
    return DEFAULT_BOARD_CARD_WIDTH;
  }
  return Math.min(DEFAULT_BOARD_CARD_WIDTH, widestCardFor(DEFAULT_COLUMNS, screen));
}

// Last width applied on screen, so a toolbar rebuilt by a refresh (search,
// filters, `board.changed`) shows its slider where the user left it.
let current = DEFAULT_BOARD_CARD_WIDTH;

// A finite number, or `null` for an absent or unreadable value. `Number('')`
// is 0 and `Number('232px')` is NaN: only a real numeric value gets through.
function finiteNumber(value) {
  if (typeof value === 'number') {
    return Number.isFinite(value) ? value : null;
  }
  if (typeof value === 'string' && value.trim() !== '') {
    const number = Number(value);
    return Number.isFinite(number) ? number : null;
  }
  return null;
}

// Whole pixels, one step apart, inside the slider's bounds (`minimum`: 160 px
// unless a caller gives the screen's). An absent or unreadable value is the
// default (`fallback`, the V1 width unless a caller gives the screen's), never
// a bound: a broken localStorage entry must not resize the board.
export function normalizeBoardCardWidth(
  value,
  fallback = DEFAULT_BOARD_CARD_WIDTH,
  minimum = MIN_BOARD_CARD_WIDTH,
) {
  const number = finiteNumber(value);
  if (number === null) {
    return fallback;
  }
  const stepped = Math.round(number / BOARD_CARD_WIDTH_STEP) * BOARD_CARD_WIDTH_STEP;
  // The bounds are step multiples, so clamping a stepped value keeps it on a
  // step: the slider never starts between two notches.
  return Math.min(MAX_BOARD_CARD_WIDTH, Math.max(minimum, stepped));
}

// `normalizeBoardCardWidth` inside the bounds of the window's screen.
function normalizeForScreen(value) {
  return normalizeBoardCardWidth(value, defaultBoardCardWidth(), minimumBoardCardWidth());
}

// `window.localStorage` when the page has one: private mode throws on access.
function defaultStorage() {
  try {
    return typeof window === 'undefined' ? null : window.localStorage;
  } catch {
    return null;
  }
}

function defaultRoot() {
  return typeof document === 'undefined' || !document.documentElement ? null : document.documentElement;
}

// Stored preference, inside the bounds of the window's screen; the screen's
// default when nothing is stored, when storage is unavailable (private mode)
// or holds a value another version wrote.
export function readBoardCardWidth(storage = defaultStorage()) {
  if (!storage) {
    return defaultBoardCardWidth();
  }
  try {
    const raw = storage.getItem(BOARD_CARD_WIDTH_STORAGE_KEY);
    return raw === null || raw === undefined ? defaultBoardCardWidth() : normalizeForScreen(raw);
  } catch {
    return defaultBoardCardWidth();
  }
}

// Stores the width, normalized so a hand-edited entry never comes back. Quota
// or private mode only disables the memory across restarts: returns the width
// that was asked for either way.
export function rememberBoardCardWidth(width, storage = defaultStorage()) {
  const normalized = normalizeForScreen(width);
  if (storage) {
    try {
      storage.setItem(BOARD_CARD_WIDTH_STORAGE_KEY, String(normalized));
    } catch {
      // Full or blocked storage: the choice still applies to this session.
    }
  }
  return normalized;
}

// Paints the width for the grid and keeps it as the current one. `root` is
// <html> in the app; a missing document (unit tests, degraded WebView) leaves
// only the current value behind.
export function applyBoardCardWidth(width, root = defaultRoot()) {
  current = normalizeForScreen(width);
  if (root && root.style) {
    root.style.setProperty(BOARD_CARD_WIDTH_PROPERTY, `${current}px`);
  }
  return current;
}

export function currentBoardCardWidth() {
  return current;
}

// Boots the preference: the stored width is painted before the first render,
// so the skeleton grid already has the remembered size.
export function initBoardCardSize(storage = defaultStorage(), root = defaultRoot()) {
  return applyBoardCardWidth(readBoardCardWidth(storage), root);
}
