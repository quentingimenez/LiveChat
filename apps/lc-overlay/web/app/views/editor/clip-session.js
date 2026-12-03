// The clip the audio/video editor tools work on: storing its recipe on the
// montage timeline, and the notice shown when the user picks a clip of the
// other kind. Kept free of the editor's DOM so these rules can be tested with
// fakes (dev/tests/editor-montage-clip.test.mjs); `av.js` passes the real
// timeline, clip and edit.

// Saves `recipe` on `clip`. An untouched clip keeps `edit: null`, which is what
// tells the timeline that no montage is needed. An unchanged recipe is not
// stored again, so putting another clip on stage never redraws the lanes under
// a drag. Returns false when the timeline refuses the recipe; the clip is then
// left unchanged.
export function saveClipEdit({ timeline, clip, recipe, edit }) {
  if (!clip) {
    return true;
  }
  const edited = Object.keys(recipe).length > 0 || edit.objects.length > 0;
  const next = edited ? recipe : null;
  if (JSON.stringify(next) !== JSON.stringify(clip.edit ?? null) && !timeline.setClipEdit(clip.id, next)) {
    return false;
  }
  clip.editorState = edited ? { edit: structuredClone(edit) } : null;
  return true;
}

// Tells the user that the picked clip belongs to the other track. The tools
// only edit the clip on stage, so the pick must not put its clip on stage.
// Returns true when a notice was shown, so the caller stops there.
export function notifyOtherKindClip({ clip, kind, notify }) {
  if (!clip || clip.track === kind) {
    return false;
  }
  notify(
    kind === 'video'
      ? 'Les outils modifient le clip affiché ; ce clip son se déplace, se coupe ou se supprime sur la frise.'
      : 'Les outils modifient le son affiché ; ce clip vidéo se déplace, se coupe ou se supprime sur la frise.',
  );
  return true;
}
