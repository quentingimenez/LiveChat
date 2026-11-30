// Board pagination: the board list is served page by page (`limit`/`offset`),
// and the client must walk every page to see the whole board. The server caps
// `limit` at 200, so a single request never returns more than 200 items.

export const BOARD_PAGE_SIZE = 200;

// Fetches every page of the board and returns the items in server order.
//
// `fetchPage({ limit, offset })` resolves to the list payload
// `{ total, limit, offset, items }`. The walk follows `total` (the number of
// board rows, which includes rows the server may skip when their asset is
// missing) and advances `offset` by the effective limit it served: stopping on
// a short page would hide those skipped rows' tail. Ids are deduplicated
// because a board change between two pages shifts the window and can repeat an
// item.
export async function fetchAllBoardItems(fetchPage, pageSize = BOARD_PAGE_SIZE) {
  const items = [];
  const seen = new Set();
  let offset = 0;
  let total = Infinity;

  while (offset < total) {
    const body = await fetchPage({ limit: pageSize, offset });
    const page = Array.isArray(body.items) ? body.items : [];
    const reported = Number(body.total);
    if (Number.isFinite(reported) && reported >= 0) {
      total = reported;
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
    // The server clamps `limit`, so its answer is the step that matters.
    const served = Number(body.limit);
    const step = Number.isFinite(served) && served > 0 ? served : page.length || pageSize;
    offset += step;
    // A payload without `total` can only be walked up to its last page.
    if (page.length === 0 || (!Number.isFinite(total) && page.length < pageSize)) {
      break;
    }
  }

  return items;
}
