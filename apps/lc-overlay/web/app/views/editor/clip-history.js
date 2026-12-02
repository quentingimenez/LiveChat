// Undo/redo history kept per montage clip.
//
// The editor has one live `history` / `historyIndex` pair for the clip on
// stage. When the stage moves to another clip, the pair is stored under the
// clip's id; when that clip comes back, it is taken back only if the entry at
// the stored index still describes the edit the editor rebuilds for the clip.
// `av.js` owns the live pair; this module owns the map and the staleness rule,
// with no DOM and no editor state.

// Stores a copy of `entries`, its current `index` and the clip's recipe JSON
// for `clipId`. A missing id, an empty history or an out-of-range index has
// nothing to remember.
export function saveClipHistory(histories, clipId, entries, index, recipe) {
  if (!clipId || !Array.isArray(entries)) {
    return;
  }
  if (!Number.isInteger(index) || index < 0 || index >= entries.length) {
    return;
  }
  histories.set(clipId, { entries: [...entries], index, recipe });
}

// Whether the clip's recipe changed since its history was stored. `showClip`
// uses it to ignore a cached `editorState` that no longer matches the model.
export function clipHistoryRecipeMismatch(histories, clipId, currentRecipe) {
  const stored = histories.get(clipId);
  return Boolean(stored) && stored.recipe !== currentRecipe;
}

// Takes the stored history of `clipId` back when its current entry is
// `currentEntry`, the JSON of the edit showClip just rebuilt. A mismatch means
// the clip changed elsewhere; the stored history is dropped and null is
// returned, so the caller starts fresh. The entry is always removed: the live
// pair is now the only owner.
export function takeClipHistory(histories, clipId, currentEntry) {
  const stored = histories.get(clipId);
  if (!stored) {
    return null;
  }
  histories.delete(clipId);
  if (stored.entries[stored.index] !== currentEntry) {
    return null;
  }
  return { entries: stored.entries, index: stored.index };
}

// Forgets every clip that no longer exists in the montage. `existingIds` is a
// Set of the ids still in the model.
export function pruneClipHistories(histories, existingIds) {
  for (const clipId of [...histories.keys()]) {
    if (!existingIds.has(clipId)) {
      histories.delete(clipId);
    }
  }
}
