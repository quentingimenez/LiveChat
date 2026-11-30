// DOM helpers. No remote data is ever injected as HTML: the DOM is built node
// by node with `h`.

import { firstGrapheme, initials } from './format.js';

// True while the user is editing a field of the settings screen. Remote updates
// must not replace that form: the next save would silently overwrite the other
// device's change with values read before it.
export function settingsControlActive() {
  const active = document.activeElement;
  return Boolean(
    active &&
      active.closest &&
      active.closest('.settings') &&
      typeof active.matches === 'function' &&
      active.matches('input, select, textarea'),
  );
}

// A settings field was edited, even if focus moved elsewhere since. Remote
// updates must treat that as an edit in progress too: focus alone is not a
// reliable "unsaved work" signal (a click on a heading blurs the field).
export function markSettingsDirty(target) {
  const root = target && target.closest && target.closest('.settings');
  if (root) {
    root.dataset.dirty = 'true';
  }
}

export function settingsFormDirty() {
  const root = document.querySelector('#view .settings');
  return Boolean(root && root.dataset.dirty === 'true');
}

export function clearSettingsDirty() {
  const root = document.querySelector('#view .settings');
  if (root) {
    delete root.dataset.dirty;
  }
}

// The shell follows the OS "reduce motion" setting: scrolling animates unless
// the user asked for less motion (the same check CSS does with its media
// query).
export function prefersReducedMotion() {
  return Boolean(window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
}

export function h(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (value === null || value === undefined || value === false) {
      continue;
    }
    if (key === 'class') {
      node.className = value;
    } else if (key.startsWith('on')) {
      node.addEventListener(key.slice(2).toLowerCase(), value);
    } else if (key === 'value' || key === 'checked' || key === 'disabled' || key === 'selected' || key === 'muted') {
      node[key] = value;
    } else {
      node.setAttribute(key, value === true ? '' : String(value));
    }
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined || child === false) {
      continue;
    }
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

// Hint shown on a slider whose double click puts it back to its default.
export const SLIDER_RESET_HINT = 'Double-clic : revenir à la valeur par défaut';

// A double click on a slider resets it to the default of the setting it
// drives. Assigning `value` alone would leave the page behind (the number next
// to the slider, the stored setting, the undo history): dispatching the
// `input` and `change` events goes through the listeners that already handle
// every manual move.
export function resetOnDoubleClick(input, defaultValue) {
  const value = Number(defaultValue);
  if (!Number.isFinite(value)) {
    return;
  }
  const text = String(value);
  if (!input.title) {
    input.title = SLIDER_RESET_HINT;
  }
  input.addEventListener('dblclick', () => {
    if (input.value === text) {
      return;
    }
    input.value = text;
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new Event('change', { bubbles: true }));
  });
}

const ICONS = {
  play: 'M7 4.5v15l12-7.5z',
  pause: 'M7 5h3.5v14H7zM13.5 5H17v14h-3.5z',
  stop: 'M6 6h12v12H6z',
  plus: 'M12 5v14M5 12h14',
  close: 'M6 6l12 12M18 6L6 18',
  video: 'M4 6h11v12H4zM15 10l5-3v10l-5-3',
  image: 'M4 5h16v14H4zM4 16l5-5 4 4 3-3 4 4',
  audio: 'M9 18V6l10-2v12M9 18a3 3 0 11-6 0 3 3 0 016 0zM19 16a3 3 0 11-6 0 3 3 0 016 0z',
  copy: 'M9 9h10v10H9zM5 15V5h10',
  mute: 'M4 9v6h4l5 4V5L8 9zM17 9l4 6M21 9l-4 6',
  sound: 'M4 9v6h4l5 4V5L8 9zM16 9a4 4 0 010 6',
  remove: 'M5 7h14M10 7V4h4v3M7 7l1 13h8l1-13',
  menu: 'M4 7h16M4 12h16M4 17h16',
  up: 'M12 19V5M5 12l7-7 7 7',
  down: 'M12 5v14M5 12l7 7 7-7',
  refresh: 'M5 12a7 7 0 0112-5l2 2M19 5v4h-4M19 12a7 7 0 01-12 5l-2-2M5 19v-4h4',
  'seek-back': 'M11 6l-6 6 6 6zM19 6l-6 6 6 6z',
  'seek-forward': 'M13 6l6 6-6 6zM5 6l6 6-6 6z',
  download: 'M12 4v11M7 10l5 5 5-5M5 20h14',
  settings:
    'M19.4 15a1.65 1.65 0 00.33 1.82l.06.06a2 2 0 01-2.83 2.83l-.06-.06a1.65 1.65 0 00-1.82-.33 1.65 1.65 0 00-1 1.51V21a2 2 0 01-4 0v-.09A1.65 1.65 0 009 19.4a1.65 1.65 0 00-1.82.33l-.06.06a2 2 0 01-2.83-2.83l.06-.06a1.65 1.65 0 00.33-1.82 1.65 1.65 0 00-1.51-1H3a2 2 0 010-4h.09A1.65 1.65 0 004.6 9a1.65 1.65 0 00-.33-1.82l-.06-.06a2 2 0 012.83-2.83l.06.06a1.65 1.65 0 001.82.33H9a1.65 1.65 0 001-1.51V3a2 2 0 014 0v.09a1.65 1.65 0 001 1.51 1.65 1.65 0 001.82-.33l.06-.06a2 2 0 012.83 2.83l-.06.06a1.65 1.65 0 00-.33 1.82V9a1.65 1.65 0 001.51 1H21a2 2 0 010 4h-.09a1.65 1.65 0 00-1.51 1zM15 12a3 3 0 11-6 0 3 3 0 016 0z',
};

// Filled glyphs; every other icon is a stroke.
const FILLED = new Set(['play', 'stop', 'seek-back', 'seek-forward']);

// Adds icons from a feature module: `{ name: 'svg path d' }`. Pass `filled`
// for glyphs drawn as a solid shape.
export function registerIcons(paths, options) {
  for (const [name, d] of Object.entries(paths)) {
    ICONS[name] = d;
    if (options && options.filled) {
      FILLED.add(name);
    }
  }
}

export function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('fill', FILLED.has(name) ? 'currentColor' : 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', '1.8');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('stroke-linejoin', 'round');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('class', 'icon');
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  path.setAttribute('d', ICONS[name] || '');
  svg.append(path);
  return svg;
}

export function avatarNode(name, avatar) {
  return avatar ? h('img', { class: 'avatar', src: avatar, alt: '' }) : h('span', { class: 'avatar' }, firstGrapheme(initials(name)));
}
