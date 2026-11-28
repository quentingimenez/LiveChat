// Pure decisions of the board's media detail window (no DOM, unit-tested in
// dev/tests/detail-actions.test.mjs): whether the hover preview may show, the
// meta line it displays, the wheel it holds back before letting the board
// scroll, and the actions the window offers.

// Two clicks closer together than this are one gesture. The preview uses it to
// tell a second click from a new one; a board card uses it to tell the second
// click of a double click from a new click on the window its first click opened.
export const DOUBLE_CLICK_WINDOW = 600;

// The preview only exists for the device setting « Ouvrir l'aperçu au survol »,
// and never over the selection mode, a shortcut capture or a dialog. An open
// card menu only holds it off the card that menu belongs to: it covers its card
// whole and would hide the menu, while the pointer moving on to another card
// still expects that card's preview.
export function previewAllowed({ hoverPreview, selecting, capturing, dialogOpen, menuOnCard } = {}) {
  return hoverPreview === true && !selecting && !capturing && !dialogOpen && !menuOnCard;
}

// The preview's one meta line: kind, then the duration and the author when
// they are known. An empty part never leaves a stray separator.
export function previewMeta({ kindLabel, duration, author } = {}) {
  return [
    kindLabel,
    duration,
    author ? `par ${author}` : '',
  ].filter(Boolean).join(' · ');
}

// The open hover preview holds the wheel back before it lets the board scroll:
// one notch is 100 px in Chromium, and the preview is fixed over its card, so
// the first notch would otherwise take it away under the pointer. Two notches
// is the small intent the board asks for; the notch that crosses the threshold
// is the first real scroll, and the notches held before it are not replayed.
export const PREVIEW_WHEEL_HOLD = 200;

// The vertical distance of one wheel event, in CSS pixels: deltaMode 0 is
// pixels, 1 lines (the 40 px of a native scroller) and 2 pages (the viewport).
// A missing or unreadable delta is no movement at all.
export function wheelDistance(event, viewportHeight) {
  const delta = Number(event && event.deltaY);
  if (!Number.isFinite(delta)) {
    return 0;
  }
  const mode = event && event.deltaMode;
  const unit = mode === 1
    ? 40
    : mode === 2
      ? Math.max(0, Number(viewportHeight) || 0)
      : 1;
  return delta * unit;
}

// One wheel step over the open preview. `held` is the distance already
// swallowed; `scroll` is the distance the board may scroll now, 0 until the
// gesture reaches `release`. The event that crosses the threshold is the first
// real scroll: only its own delta is returned, not the held distance. Turning
// the other way starts a new gesture: back and forth under the pointer must not
// add up to a scroll.
export function previewWheelStep({ held = 0, delta = 0, release = PREVIEW_WHEEL_HOLD } = {}) {
  const swallowed = Number.isFinite(held) ? held : 0;
  const step = Number.isFinite(delta) ? delta : 0;
  if (step === 0) {
    return { held: swallowed, scroll: 0 };
  }
  const start = swallowed !== 0 && Math.sign(step) !== Math.sign(swallowed) ? 0 : swallowed;
  const total = start + step;
  if (Math.abs(total) < release) {
    return { held: total, scroll: 0 };
  }
  return { held: 0, scroll: step };
}

// Which actions the information column offers, in display order. The origin
// link and the media's facts are shown in the column itself, so only the true
// commands remain; each appears with the right (or the source) that the drawer
// and the context menu already honoured.
export function detailActionIds({ canPlay, canOpenEditor, canRefresh, canImport, canDelete } = {}) {
  const ids = [];
  if (canPlay) {
    ids.push('play');
  }
  if (canOpenEditor) {
    ids.push('edit');
  }
  if (canRefresh) {
    ids.push('refresh');
  }
  if (canImport) {
    ids.push('import');
  }
  if (canDelete) {
    ids.push('delete');
  }
  return ids;
}
