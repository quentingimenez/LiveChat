// The board's page while its window stays closed.
//
// Closing the board only hides its window: the page kept running, with every
// picture it had decoded, for as long as the overlay ran. Once the board has
// stayed hidden for RELEASE_AFTER_HIDDEN_MS and the page holds nothing the user
// would lose, the page asks the shell to unload it (`board_release`): an empty
// page takes its place, and the shell loads the board again when it is shown
// (windows.rs). The shell refuses while the board is still on the screen
// (minimized) or an upload runs; the page then asks again later.

export const RELEASE_AFTER_HIDDEN_MS = 2 * 60 * 1000;
export const RELEASE_RETRY_MS = 60 * 1000;

// Uploads that only live in this page: the file is sent from it, or its card
// offers to send it again. A conversion runs on the server and shows up in the
// reloaded board.
const UNFINISHED_UPLOADS = new Set(['waiting', 'sending', 'failed']);

// Whether the page holds work it would lose if it were unloaded (pure): an
// open dialog (an editor, a form), unsaved settings, a preview still playing
// in the closed board, or an upload that only lives in this page.
export function pageHoldsWork({ dialogOpen = false, settingsDirty = false, mediaPlaying = false, uploads = [] } = {}) {
  return (
    Boolean(dialogOpen) ||
    Boolean(settingsDirty) ||
    Boolean(mediaPlaying) ||
    uploads.some((entry) => entry && !entry.cancelled && UNFINISHED_UPLOADS.has(entry.status))
  );
}

// Whether an audio or video element of the page is playing.
export function mediaPlaying(doc = document) {
  return Array.from(doc.querySelectorAll('audio, video')).some((media) => !media.paused && !media.ended);
}

// Follows `doc.hidden` and calls `release()` (true when the shell unloads the
// page) once the page has been hidden long enough and `holdsWork()` is false.
export function initPageRelease({
  doc = document,
  timers = globalThis,
  holdsWork = () => false,
  release,
}) {
  let timer = null;

  function stop() {
    if (timer !== null) {
      timers.clearTimeout(timer);
      timer = null;
    }
  }

  function arm(delay) {
    stop();
    timer = timers.setTimeout(check, delay);
  }

  async function check() {
    timer = null;
    if (!doc.hidden) {
      return;
    }
    if (holdsWork()) {
      arm(RELEASE_RETRY_MS);
      return;
    }
    let released = false;
    try {
      released = (await release()) === true;
    } catch {
      released = false;
    }
    // Refused or failed: the page is still here, try again while hidden.
    if (!released && doc.hidden && timer === null) {
      arm(RELEASE_RETRY_MS);
    }
  }

  function follow() {
    if (doc.hidden) {
      arm(RELEASE_AFTER_HIDDEN_MS);
    } else {
      stop();
    }
  }

  doc.addEventListener('visibilitychange', follow);
  // A board created hidden at startup never sees a visibilitychange.
  follow();

  return {
    dispose() {
      stop();
      doc.removeEventListener('visibilitychange', follow);
    },
  };
}
