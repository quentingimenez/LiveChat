// Category sidebar of the settings pages: where it sits and which category is
// current.
//
// On a wide board the centred 880 px column leaves room on its left for the
// list (under « Retour »); otherwise the list is a bar at the top of the page.

import { settingsBackInMargin } from './settings-back.js';

// Width of the list in the margin (`.settings-nav.is-in-margin
// .settings-nav-list` in settings.css).
export const SETTINGS_NAV_WIDTH = 180;

// A section is current once its top is within this distance of the top of the
// view: below the sticky list or bar, with a little room.
export const SETTINGS_NAV_THRESHOLD = 96;

export function settingsNavInMargin(scrollerWidth) {
  return settingsBackInMargin({ scrollerWidth, buttonWidth: SETTINGS_NAV_WIDTH });
}

// Index of the current section, from each section's top relative to the view:
// the last one whose top reached `threshold`, the first one before any did,
// and the last one once the view cannot scroll further (a short last section
// never reaches the top). -1 without sections.
export function activeSectionIndex({ tops, threshold = SETTINGS_NAV_THRESHOLD, atBottom = false }) {
  if (!Array.isArray(tops) || tops.length === 0) {
    return -1;
  }
  if (atBottom) {
    return tops.length - 1;
  }
  let active = 0;
  tops.forEach((top, index) => {
    if (top <= threshold) {
      active = index;
    }
  });
  return active;
}
