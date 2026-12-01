// Board changes applied one at a time to an already loaded board. Pure
// orchestration: state, network, painting and cache writes are injected, so the
// module can be unit-tested under Node while data.js owns the real side effects.
//
// A hint either leaves at once (deletion) or reads that single item and upserts
// it. Anything uncertain falls back to the coalesced full reload. Every answer
// carries the per-item sequence, the full-load epoch and the guild the read was
// started for: a late answer that lost any of them is dropped instead of
// painting over fresher data.

import { removeBoardItem, upsertBoardItem } from './board-pagination.js';

// `deps`:
//   getState() -> { activeGuildId, itemsLoaded, itemsComplete, items }
//   loadsInFlight() -> number of full board loads in flight
//   loadEpoch() -> current full-load epoch number
//   fetchItem(guildId, itemId) -> Promise of { item }
//   reload() -> request the coalesced full reload
//   commit(guildId, items) -> store the new list, prune the selection, write
//                              the guild cache and repaint
//   afterUpsert() -> called after an upsert commit (media URL refresh timer)
export function createBoardChangeApplier(deps) {
  const {
    getState,
    loadsInFlight,
    loadEpoch,
    fetchItem,
    reload,
    commit,
    afterUpsert,
  } = deps;

  // Per-item sequence of `board-changed` hints: a single-item read started for
  // an older event must not paint after a newer event for the same media. One
  // map per applier, like the module-level map data.js used to own.
  const itemChangeSeq = new Map();

  return function applyBoardChange(payload) {
    if (!payload || !payload.guildId) {
      return;
    }
    const state = getState();
    if (payload.guildId !== state.activeGuildId) {
      return;
    }
    const { guildId, itemId, change } = payload;
    if (
      !itemId ||
      (change !== 'added' && change !== 'updated' && change !== 'deleted') ||
      !state.itemsLoaded ||
      !state.itemsComplete ||
      loadsInFlight() > 0
    ) {
      reload();
      return;
    }
    const seq = (itemChangeSeq.get(itemId) || 0) + 1;
    itemChangeSeq.set(itemId, seq);

    const removeLocally = () => {
      commit(guildId, removeBoardItem(getState().items, itemId));
    };

    if (change === 'deleted') {
      removeLocally();
      return;
    }

    const epoch = loadEpoch();
    // A full load started while this read is pending owns the newer list, and a
    // guild switch means the cards now belong to another guild.
    const isStale = () =>
      itemChangeSeq.get(itemId) !== seq ||
      loadEpoch() !== epoch ||
      guildId !== getState().activeGuildId;

    return fetchItem(guildId, itemId)
      .then((body) => {
        if (isStale()) {
          return;
        }
        if (!body || !body.item) {
          reload();
          return;
        }
        commit(guildId, upsertBoardItem(getState().items, body.item));
        afterUpsert();
      })
      .catch((error) => {
        if (isStale()) {
          return;
        }
        if (error && error.code === 'item_not_found') {
          removeLocally();
          return;
        }
        reload();
      });
  };
}
