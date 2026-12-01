// Board pagination: the board is served page by page with an opaque cursor.
// The first page is small so the board paints quickly, the next ones take the
// server's maximum. The client walks every page to see the whole board.
//
// Pure functions only (no DOM, no app state): `data.js` owns the state and the
// network.

export const BOARD_FIRST_PAGE_SIZE = 48;
export const BOARD_PAGE_SIZE = 200;

// A broken server must not keep the walk running forever. A cursor is supposed
// to move forward, so seeing one twice is a loop; the page cap catches a server
// that invents a new cursor on every page.
const MAX_PAGES = 10000;

export function boardItemsPath({ limit, cursor } = {}) {
  let path = `/overlay/media-board/items?limit=${limit}`;
  if (typeof cursor === 'string' && cursor.length > 0) {
    path += `&cursor=${encodeURIComponent(cursor)}`;
  }
  return path;
}

function paginationLoopError() {
  const error = new Error('Board pagination loop detected.');
  error.code = 'pagination_loop';
  return error;
}

// Fetches every page of the board and returns `{ items, total }` in server
// order (`createdAt` descending, then `id` ascending).
//
// `fetchPage({ limit, cursor })` resolves to
// `{ items, nextCursor, total, limit }`. The first page is fetched with
// `firstPageSize` and a null cursor, the following ones with `pageSize` and the
// previous `nextCursor`, until `nextCursor` is null. `onFirstPage` is called
// once with a copy of the items read so far, the first page's `total`, and
// whether the walk is already complete, so the board can paint early.
//
// Ids are deduplicated (the first occurrence wins) because a board change
// between two pages can repeat an item. A rejected page rejects the whole walk:
// a partial board must never be mistaken for the complete one.
export async function fetchBoardItems(fetchPage, options = {}) {
  const firstPageSize = options.firstPageSize ?? BOARD_FIRST_PAGE_SIZE;
  const pageSize = options.pageSize ?? BOARD_PAGE_SIZE;
  const onFirstPage = options.onFirstPage;
  const items = [];
  const seen = new Set();
  const usedCursors = new Set();
  let total = null;
  let cursor = null;
  let pages = 0;

  while (true) {
    pages += 1;
    const body = (await fetchPage({
      limit: pages === 1 ? firstPageSize : pageSize,
      cursor,
    })) || {};
    const page = Array.isArray(body.items) ? body.items : [];
    if (pages === 1) {
      total = typeof body.total === 'number' && Number.isFinite(body.total) ? body.total : null;
    }
    for (const item of page) {
      if (!item) {
        continue;
      }
      if (item.id && seen.has(item.id)) {
        continue;
      }
      if (item.id) {
        seen.add(item.id);
      }
      items.push(item);
    }
    const nextCursor = body.nextCursor;
    const hasNext = typeof nextCursor === 'string' && nextCursor.length > 0;
    if (pages === 1 && typeof onFirstPage === 'function') {
      onFirstPage({ items: items.slice(), total, complete: !hasNext });
    }
    if (!hasNext) {
      break;
    }
    if (usedCursors.has(nextCursor) || pages >= MAX_PAGES) {
      throw paginationLoopError();
    }
    usedCursors.add(nextCursor);
    cursor = nextCursor;
  }

  return { items, total };
}

// Inserts `item` in the board order on a new array: `createdAt` descending
// (ISO strings compare chronologically), then `id` ascending. An item whose
// date cannot be parsed goes first, where an unknown age is least surprising.
export function upsertBoardItem(items, item) {
  const list = Array.isArray(items) ? items.slice() : [];
  if (!item) {
    return list;
  }
  const existing = list.findIndex((entry) => entry && entry.id === item.id);
  if (existing !== -1) {
    list[existing] = item;
    return list;
  }
  const at = Date.parse(item.createdAt);
  if (Number.isNaN(at)) {
    list.unshift(item);
    return list;
  }
  let index = 0;
  while (index < list.length) {
    const candidate = list[index];
    const candidateAt = Date.parse(candidate && candidate.createdAt);
    // Entries with an unknown date already sort first: keep the new item
    // behind them.
    if (Number.isNaN(candidateAt)) {
      index += 1;
      continue;
    }
    if (at > candidateAt || (at === candidateAt && String(item.id) < String(candidate.id))) {
      break;
    }
    index += 1;
  }
  list.splice(index, 0, item);
  return list;
}

// Returns a new array without `id`, even when the item is absent.
export function removeBoardItem(items, id) {
  return (Array.isArray(items) ? items : []).filter((item) => !item || item.id !== id);
}
