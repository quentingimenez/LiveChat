// Le compte à rebours de l'overlay suit l'horloge du média, pas la durée
// arrondie du job.
//
// La durée d'un asset est arrondie au supérieur (`durationSec` = plafond de la
// durée sondée) et l'offset de départ d'un item de board est arrondi à la
// seconde entière côté job alors que le lecteur cherche le centième exact : le
// compte à rebours doit donc se recaler sur `duration - currentTime` de
// l'élément qu'il affiche. Sans cela il annonce une seconde de plus que le
// média ne dure et sa dernière seconde dure moins d'une seconde : il saute de
// « 00:01 » à la disparition au lieu d'atteindre « 00:00 ».
//
// Ce fichier protège ces invariants : à chaque tick l'affichage vaut l'arrondi
// supérieur du temps restant réel du média, la dernière seconde dure une
// seconde entière, la durée du job garde son rôle de plafond (trim), et une
// image, un média à l'autoplay refusé ou une durée inconnue gardent le compte
// à rebours nominal. Depuis les durées exactes, le minuteur part de
// `durationCs` (centièmes) quand le serveur l'émet, et de `durationSec` seul
// sinon.

import assert from 'node:assert/strict';
import test from 'node:test';

import { createOverlayLegacyCountdownUtils } from '../../web/dist/renderer/overlay/legacy-countdown-utils.js';
import { createOverlayLegacyPlayFlowUtils } from '../../web/dist/renderer/overlay/legacy-play-flow-utils.js';
import { createOverlayLegacyPlaybackUtils } from '../../web/dist/renderer/overlay/legacy-playback-utils.js';
import { createOverlayLegacyRuntimePlaybackCountdownHandlersUtils } from '../../web/dist/renderer/overlay/legacy-runtime-playback-countdown-handlers-utils.js';
import { createOverlayLegacyUtils } from '../../web/dist/renderer/overlay/legacy-utils.js';

// Minimal DOM stand-ins for the renderer's `instanceof` checks.
class FakeElement {
  constructor() {
    this.style = { setProperty() {}, display: '' };
    this.textContent = '';
  }
}
class FakeMediaElement extends FakeElement {
  constructor(durationSec) {
    super();
    this.duration = durationSec;
    this.currentTime = 0;
    this.paused = true;
    this.ended = false;
    this.dataset = {};
  }
}
globalThis.HTMLElement = FakeElement;
globalThis.HTMLMediaElement = FakeMediaElement;

const TICK_MS = 50;
const MAX_TICKS = 400;
const utils = createOverlayLegacyUtils();
const playbackUtils = createOverlayLegacyPlaybackUtils();
const countdownUtils = createOverlayLegacyCountdownUtils();
const playFlowUtils = createOverlayLegacyPlayFlowUtils();

// The real countdown utilities, driven by a media whose clock advances with
// the wall clock, the way the browser runs them. The overlay's `ended`
// listener ends the playback when the element reaches its end.
function harness({ jobDurationSec, mediaDurationSec = null, startedAtSec = 0, playing = true, progressive = null }) {
  const clock = { now: 0 };
  const media =
    mediaDurationSec === null
      ? null
      : Object.assign(new FakeMediaElement(mediaDurationSec), {
          currentTime: startedAtSec,
          paused: !playing,
        });
  const state = {
    activePlayableElement: media,
    progressive,
    countdownState: { timer: null, remainingMs: null, lastTickAtMs: null, paused: false, autoClear: false },
  };
  const layer = new FakeElement();
  const ticks = [];
  const clears = [];

  const render = () =>
    countdownUtils.renderCountdown({
      countdownLayer: layer,
      countdownState: state.countdownState,
      normalizeRemainingCountdownMs: playbackUtils.normalizeRemainingCountdownMs,
      formatRemainingTime: utils.formatRemainingTime,
      scheduleMediaHeaderLayout: () => {},
    });
  const getMediaRemainingMs = () => playbackUtils.getMediaRemainingMs(state.activePlayableElement, state.progressive);

  function update() {
    countdownUtils.updateCountdown({
      countdownState: state.countdownState,
      tickCountdown: playbackUtils.tickCountdown,
      renderCountdown: render,
      clearCountdownTimer: () => {
        state.countdownState.timer = null;
      },
      isActiveMediaStillRunning: playbackUtils.isActiveMediaStillRunning,
      activePlayableElement: state.activePlayableElement,
      shouldClearOverlayAfterCountdown: playbackUtils.shouldClearOverlayAfterCountdown,
      clearOverlay: endPlayback,
      getMediaRemainingMs,
      nowMs: () => clock.now,
    });
  }

  function startCountdownWith(durationSec, options = { autoClear: false }) {
    countdownUtils.startCountdown({
      durationSec,
      countdownLayer: layer,
      options,
      countdownState: state.countdownState,
      clearCountdownTimer: () => {
        state.countdownState.timer = null;
      },
      renderCountdown: render,
      setInterval: () => {
        state.countdownState.timer = 1;
        return 1;
      },
      updateCountdown: update,
      getMediaRemainingMs,
      nowMs: () => clock.now,
    });
  }

  function start(options = { autoClear: false }) {
    startCountdownWith(jobDurationSec, options);
  }

  function pauseCountdown() {
    countdownUtils.pauseCountdown({
      countdownState: state.countdownState,
      updateCountdown: update,
    });
  }

  function seekCountdown(remainingMs) {
    countdownUtils.seekCountdown({
      countdownState: state.countdownState,
      remainingMs,
      renderCountdown: render,
      nowMs: () => clock.now,
    });
  }

  function endPlayback() {
    if (clears.length > 0) {
      return;
    }
    clears.push({ atMs: clock.now, text: layer.textContent });
    state.countdownState.timer = null;
  }

  // One interval tick: the wall clock and the media clock advance together.
  // The media clock is rounded back to the millisecond so a fractional
  // duration ends exactly on its last tick.
  function tick(ms = TICK_MS) {
    clock.now += ms;
    if (media !== null && !media.paused && !media.ended) {
      const next = Math.round((media.currentTime + ms / 1000) * 1000) / 1000;
      media.currentTime = Math.min(media.duration, next);
      if (media.currentTime >= media.duration) {
        media.ended = true;
      }
    }
    if (state.countdownState.timer !== null) {
      update();
    }
    if (media !== null && media.ended) {
      endPlayback();
    }
    ticks.push({ atMs: clock.now, text: layer.textContent });
    return layer.textContent;
  }

  return {
    start,
    startCountdown: startCountdownWith,
    tick,
    pauseCountdown,
    seekCountdown,
    text: () => layer.textContent,
    media: () => media,
    ticks: () => ticks,
    clears: () => clears,
    remainingMs: () => state.countdownState.remainingMs,
    paused: () => state.countdownState.paused,
  };
}

// What the countdown must show: the ceiling of the media's own remaining time,
// rounded to the millisecond like the renderer does.
function mediaDisplay(media) {
  return utils.formatRemainingTime(Math.max(0, Math.round((media.duration - media.currentTime) * 1000)));
}

function runUntilClear(h) {
  for (let i = 0; i < MAX_TICKS && h.clears().length === 0; i += 1) {
    h.tick();
  }
  return h.clears()[0];
}

// Runs the real play flow on the harness: the flow resolves the countdown
// duration from the payload and starts it on the same countdown utilities.
async function runPlayFlowOn(h, payload) {
  await playFlowUtils.runPlayFlow({
    payload,
    clearOverlay: () => {},
    startPlaybackSession: () => {},
    applyOverlayInfo: () => {},
    renderTweetCard: () => false,
    renderMedia: async () => {},
    applyMediaHeaderAuthor: () => {},
    applyMediaFooterText: () => {},
    logRenderError: () => {},
    reportError: () => {},
    startCountdown: (durationSec, options) => h.startCountdown(durationSec, options),
    pauseCountdown: () => h.pauseCountdown(),
    setResetTimer: () => {},
    setTimeout: () => 1,
    clearCountdown: () => {},
  });
}

test('the countdown follows the media clock, not the rounded job duration', () => {
  // A 6.008 s asset is reported as 7 s: the countdown must not run 1 s late.
  const h = harness({ jobDurationSec: 7, mediaDurationSec: 6.008 });
  h.start();
  const media = h.media();
  assert.equal(h.text(), mediaDisplay(media), 'affichage au démarrage');
  while (h.clears().length === 0) {
    const text = h.tick();
    if (h.clears().length > 0) {
      break;
    }
    assert.equal(
      text,
      mediaDisplay(media),
      `à ${Math.round(media.currentTime * 1000)} ms de média, l'affichage doit valoir le temps restant réel`,
    );
  }
});

test('the countdown follows durationCs when the server sends centiseconds', async () => {
  // The server reports the played duration exactly (640 cs) and keeps the
  // rounded `durationSec: 7` for older clients: the countdown must start on
  // 6.4 s, not 7 s, and reach 00:00 at 6.4 s.
  const h = harness({});
  await runPlayFlowOn(h, { durationSec: 7, durationCs: 640 });
  assert.equal(h.remainingMs(), 6400, 'le minuteur démarre sur 6.4 s, pas sur 7 s');
  assert.equal(h.text(), '00:07');
  const cleared = runUntilClear(h);
  assert.equal(cleared.text, '00:00');
  assert.equal(cleared.atMs, 6400, `le compte à rebours se termine à 6.4 s, pas à ${cleared.atMs} ms`);
});

test('an image with durationCs 601 clears at 6010 ms, not at 7000 ms', async () => {
  // 601 cs is 6.01 s; `durationSec: 7` is only its rounded ceiling. The
  // countdown must reach 00:00 and clear the image at 6.01 s on its own,
  // without waiting for the play flow's auto-clear fallback.
  const h = harness({});
  await runPlayFlowOn(h, {
    durationSec: 7,
    durationCs: 601,
    media: { kind: 'image', url: 'assets/test-media.svg' },
  });
  assert.equal(h.remainingMs(), 6010, 'le compteur part de 6,01 s');
  assert.equal(h.text(), '00:07');
  for (let i = 0; i < 700 && h.clears().length === 0; i += 1) {
    h.tick(10);
  }
  const cleared = h.clears()[0];
  assert.ok(cleared, 'l’image a disparu');
  assert.equal(cleared.atMs, 6010, 'la disparition part de 6,01 s, pas de 7 s');
  assert.equal(cleared.text, '00:00');
});

test('a held preview freezes the durationCs countdown', async () => {
  // A layout preview (`hold`) freezes the countdown but must still show the
  // exact duration: 6.4 s displays 00:07 and stays there.
  const h = harness({ mediaDurationSec: 30 });
  await runPlayFlowOn(h, {
    durationSec: 7,
    durationCs: 640,
    hold: true,
    test: true,
    media: { kind: 'video', url: 'assets/test-media.mp4' },
  });
  assert.equal(h.remainingMs(), 6400, 'la prévisualisation part de 6.4 s');
  assert.equal(h.paused(), true, 'la prévisualisation est figée');
  assert.equal(h.text(), '00:07');
  h.tick();
  h.tick();
  assert.equal(h.paused(), true);
  assert.equal(h.remainingMs(), 6400, 'le minuteur reste figé pendant la prévisualisation');
  assert.equal(h.text(), '00:07');
});

test('durationCs never runs past the real media end', async () => {
  // #274 stays in force: a `durationCs` longer than the element cannot run
  // past the media's own clock.
  const h = harness({ mediaDurationSec: 6 });
  await runPlayFlowOn(h, {
    durationSec: 9,
    durationCs: 900,
    media: { kind: 'video', url: 'assets/test-media.mp4' },
  });
  assert.equal(h.remainingMs(), 6000, 'le plafond média ramène le minuteur à 6 s');
  assert.equal(h.text(), '00:06');
  const cleared = runUntilClear(h);
  assert.equal(cleared.atMs, 6000);
  assert.equal(cleared.text, '00:00');
});

test('the last second is shown for a whole second and the counter reaches 00:00', () => {
  const h = harness({ jobDurationSec: 7, mediaDurationSec: 6 });
  h.start();
  for (let i = 0; i < MAX_TICKS && h.clears().length === 0; i += 1) {
    h.tick();
  }
  const firstOne = h.ticks().find((sample) => sample.text === '00:01');
  assert.ok(firstOne, 'la dernière seconde a été affichée');
  const cleared = h.clears()[0];
  assert.ok(cleared, 'la disparition a eu lieu');
  assert.equal(cleared.text, '00:00', 'le compteur atteint 00:00 au lieu de disparaître sur 00:01');
  assert.ok(
    cleared.atMs - firstOne.atMs >= 950,
    `la dernière seconde dure ${cleared.atMs - firstOne.atMs} ms au lieu de 1000 ms`,
  );
});

test('an hour-long media counts down in H:MM:SS and still reaches 00:00', () => {
  // A 90 min job is 5400 s: at 0 ms the countdown must read "1:30:00", not
  // "90:00", and it must still reach "00:00" on the media's own end.
  const h = harness({ jobDurationSec: 5400, mediaDurationSec: 5400 });
  h.start();
  assert.equal(h.text(), '1:30:00', 'affichage initial du compteur');
  // Jump to the media's last second: the countdown keeps the MM:SS form below
  // an hour and shows the last second for a whole second.
  h.tick(5_399_000);
  assert.equal(h.text(), '00:01', 'la seconde avant la fin reste en MM:SS');
  const cleared = runUntilClear(h);
  assert.equal(cleared.text, '00:00', 'le compteur atteint 00:00');
  assert.equal(cleared.atMs, 5_400_000, 'le compte à rebours se termine avec le média');
});

test('a fractional start offset seeks and counts the same remaining time', () => {
  // A 12.1 s asset is reported as 13 s; the 2.5 s offset makes the job count
  // 11 s (13 - floor(2.5)) while the player starts 9.6 s before the end.
  const h = harness({ jobDurationSec: 11, mediaDurationSec: 12.1, startedAtSec: 2.5 });
  h.start();
  const media = h.media();
  assert.equal(h.text(), mediaDisplay(media), 'affichage au démarrage : 9.6 s restantes, pas 11 s');
  assert.equal(h.text(), '00:10');
  while (h.clears().length === 0) {
    const text = h.tick();
    if (h.clears().length > 0) {
      break;
    }
    assert.equal(text, mediaDisplay(media), 'affichage pendant la lecture');
  }
  assert.equal(h.clears()[0].text, '00:00');
});

test('the job duration still caps a media the job stops before its end', () => {
  const h = harness({ jobDurationSec: 5, mediaDurationSec: 60 });
  h.start();
  assert.equal(h.text(), '00:05', 'le plafond du job reste la durée affichée');
  for (let i = 0; i < 120 && h.clears().length === 0; i += 1) {
    h.tick();
  }
  assert.equal(h.text(), '00:00');
  assert.equal(h.clears().length, 0, 'le média joue encore : pas de disparition sur le zéro');
  assert.equal(playbackUtils.isActiveMediaStillRunning(h.media()), true);
});

test('an image keeps the nominal countdown and clears on zero', () => {
  const h = harness({ jobDurationSec: 5 });
  h.start({ autoClear: true });
  assert.equal(h.text(), '00:05');
  const cleared = runUntilClear(h);
  assert.equal(cleared.text, '00:00');
  assert.equal(cleared.atMs, 5000);
});

test('a media that never plays keeps the wall-clock countdown', () => {
  // Autoplay refused: the element stays paused at 0, so its clock cannot
  // shorten the countdown (that would freeze the card forever).
  const h = harness({ jobDurationSec: 7, mediaDurationSec: 6.008, playing: false });
  h.start();
  assert.equal(h.text(), '00:07');
  for (let i = 0; i < 10; i += 1) {
    h.tick();
  }
  assert.equal(h.text(), '00:07', "l'horloge murale garde la main tant que le média ne joue pas");
});

test('an unknown media duration (stream) keeps the nominal countdown', () => {
  const h = harness({ jobDurationSec: 7, mediaDurationSec: Number.POSITIVE_INFINITY });
  h.start();
  assert.equal(h.text(), '00:07');
  h.tick();
  assert.equal(h.text(), '00:07');
});

test('a frozen countdown stays frozen even if the media clock moves', () => {
  const h = harness({ jobDurationSec: 7, mediaDurationSec: 6 });
  h.start();
  for (let i = 0; i < 5; i += 1) {
    h.tick();
  }
  const frozen = h.text();
  h.pauseCountdown();
  const media = h.media();
  // The guild pause desyncs the media clock from the countdown.
  media.currentTime += 2;
  h.tick();
  assert.equal(h.paused(), true);
  assert.equal(h.text(), frozen);
});

test('a shared seek moves the countdown and preserves the pause', () => {
  const h = harness({ jobDurationSec: 20, mediaDurationSec: 20 });
  h.start();
  for (let i = 0; i < 4; i += 1) {
    h.tick(1000);
  }
  assert.equal(h.text(), '00:16');

  const media = h.media();
  media.currentTime = 12;
  h.seekCountdown(8000);
  assert.equal(h.text(), '00:08');
  h.tick(1000);
  assert.equal(h.text(), '00:07');

  h.pauseCountdown();
  h.tick(1000);
  assert.equal(h.text(), '00:07');
  media.currentTime = 15;
  h.seekCountdown(5000);
  assert.equal(h.text(), '00:05');
  h.tick(1000);
  assert.equal(h.text(), '00:05', 'le compteur reste figé pendant la pause');
  assert.equal(h.paused(), true);
});

// A media still being received plays from a growing stream: its element only
// knows the part received so far, so `duration` is the end of that part, not
// the end of the media.
const PROGRESSIVE = { url: 'https://example.test/media/stream', baseSec: 0, attempt: 0, targetSec: 0 };

test('a media still being received counts down its whole duration, not the part received', () => {
  // 90 s job; the element has received 2 s and stays 2 s ahead of the player.
  const h = harness({ jobDurationSec: 90, mediaDurationSec: 2, progressive: PROGRESSIVE });
  h.start();
  assert.equal(h.text(), '01:30', 'le compteur part de la durée du média, pas des 2 s reçues');
  const media = h.media();
  for (let second = 1; second <= 14; second += 1) {
    media.duration = media.currentTime + 3;
    h.tick(1000);
  }
  assert.equal(h.text(), '01:16', 'après 14 s de lecture il reste 76 s');
  assert.equal(h.clears().length, 0);
});

test('a received part that ends does not bring the countdown of a progressive media to zero', () => {
  // The stream stalls: the player reaches the end of what it received.
  const h = harness({ jobDurationSec: 90, mediaDurationSec: 2, progressive: PROGRESSIVE });
  h.start();
  h.tick(1000);
  h.tick(900);
  assert.equal(h.text(), '01:29', 'le compteur ne suit pas la fin de la partie reçue');
});

// The real runtime handlers, with the real countdown utilities: what the page
// runs when a `play` starts its countdown.
function runtimeCountdown({ progressive, mediaDurationSec }) {
  const layer = new FakeElement();
  const media = Object.assign(new FakeMediaElement(mediaDurationSec), { paused: false });
  const state = {
    resetTimer: null,
    countdownState: { timer: null, remainingMs: null, lastTickAtMs: null, paused: false, autoClear: false },
    playbackSyncTimer: null,
    activePlayableElement: media,
    activePlayback: null,
    activeObjectUrl: null,
    progressive,
  };
  const created = createOverlayLegacyRuntimePlaybackCountdownHandlersUtils().createRuntimePlaybackCountdownHandlers({
    nodes: { countdownLayer: layer },
    state,
    utils,
    countdownUtils,
    playbackUtils,
    playbackSessionUtils: { emitPlaybackState: () => {}, getDerivedPlaybackState: () => 'playing' },
    overlayResetUtils: { releaseObjectUrl: () => null, resetOverlayLayers: () => {} },
    clearMediaHeaderLayoutRaf: () => {},
    resetMediaFrameState: () => {},
    scheduleMediaHeaderLayout: () => {},
    reportPlaybackState: () => {},
    reportPlaybackStop: () => {},
    setTimeout: () => 1,
    clearTimeout: () => {},
    setInterval: () => 1,
    clearInterval: () => {},
    nowMs: () => 0,
    logDebug: () => {},
  });
  return { ...created, state, layer };
}

test('the page starts the countdown of a progressive media on the job duration', () => {
  const page = runtimeCountdown({ progressive: PROGRESSIVE, mediaDurationSec: 2 });
  page.startCountdown(90);
  assert.equal(page.state.countdownState.remainingMs, 90_000);
  assert.equal(page.layer.textContent, '01:30');
});

test('the page still ends the countdown of a complete media with its element', () => {
  const page = runtimeCountdown({ progressive: null, mediaDurationSec: 6 });
  page.startCountdown(9);
  assert.equal(page.state.countdownState.remainingMs, 6000);
  assert.equal(page.layer.textContent, '00:06');
});
