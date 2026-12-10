/**
 * Loading indicator of the media on screen.
 *
 * While a video or a sound waits for its data (a seek to a position not
 * received yet, a stalled network, a live reconnecting), its last picture
 * stays on screen and a small spinning circle appears over it. It only shows
 * after `LOADING_DELAY_MS`, so a seek served at once never flashes it, and
 * never before the media showed anything: the first load keeps today's look.
 *
 * Pure ES module: the document and the timers are injected, so the Node unit
 * tests drive it with fakes.
 */

export const LOADING_DELAY_MS = 300;

const HAVE_FUTURE_DATA = 3;

const WATCHED_EVENTS = [
  'loadeddata',
  'waiting',
  'seeking',
  'seeked',
  'playing',
  'canplay',
  'pause',
  'ended',
  'emptied',
  'error',
];

/**
 * Whether a media that already showed its content is waiting for data.
 *
 * @param {{ seeking?: boolean, paused?: boolean, ended?: boolean, readyState?: number, error?: unknown }} element
 * @param {{ hadData: boolean, held: boolean }} state
 * @returns {boolean}
 */
export function isWaitingForData(element, { hadData, held }) {
  if (!hadData) {
    return false;
  }
  if (held) {
    return true;
  }
  // A media that failed waits for nothing (a live holds its reconnection).
  if (element.error) {
    return false;
  }
  if (element.seeking) {
    return true;
  }
  return !element.paused && !element.ended && element.readyState < HAVE_FUTURE_DATA;
}

/**
 * Adds the indicator to `container` (after the media: the header layout
 * measures the first child) and keeps it in step with `element`.
 *
 * `hold()` shows it until the media plays again, for a wait the element does
 * not report itself (the delay before a live reconnects).
 *
 * @param {{
 *   element: HTMLMediaElement,
 *   container: HTMLElement,
 *   document: Document,
 *   setTimeout: (callback: () => void, delayMs: number) => unknown,
 *   clearTimeout: (id: unknown) => void,
 * }} options
 * The indicator goes with the media frame when the overlay clears it.
 *
 * @returns {{ node: HTMLElement, hold(): void }}
 */
export function attachLoadingIndicator({ element, container, document, setTimeout, clearTimeout }) {
  const node = document.createElement('div');
  node.className = 'overlay-media-loading';
  node.setAttribute('aria-hidden', 'true');
  container.appendChild(node);

  // The media is attached before it loads: it showed nothing yet.
  const state = { hadData: false, held: false };
  let timer = null;

  const update = () => {
    if (!isWaitingForData(element, state)) {
      clearTimeout(timer);
      timer = null;
      node.classList.remove('is-visible');
      return;
    }
    if (timer !== null) {
      return;
    }
    timer = setTimeout(() => {
      timer = null;
      node.classList.add('is-visible');
    }, LOADING_DELAY_MS);
  };

  const onEvent = (event) => {
    if (event.type === 'loadeddata') {
      state.hadData = true;
    }
    if (event.type === 'playing') {
      state.held = false;
    }
    update();
  };

  for (const name of WATCHED_EVENTS) {
    element.addEventListener(name, onEvent);
  }

  return {
    node,
    hold() {
      state.held = true;
      update();
    },
  };
}
