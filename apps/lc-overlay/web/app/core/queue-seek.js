// Geometry of the on-air seek bar. Pure, so the ratio can be tested without a
// DOM and the bar can share the exact same clamp as the click handler.

// Pointer position over a track element, as a 0..1 ratio. A missing or empty
// rectangle (element not laid out yet) targets the start instead of NaN.
export function seekRatioFromPointer(clientX, rect) {
  const width = Number(rect && rect.width);
  if (!Number.isFinite(clientX) || !Number.isFinite(width) || width <= 0) {
    return 0;
  }
  const left = Number(rect.left) || 0;
  return Math.min(1, Math.max(0, (clientX - left) / width));
}
