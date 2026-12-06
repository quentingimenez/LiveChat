// Playback of the montage preview.
//
// The preview keeps no timeline state of its own: the model's playhead is the
// only clock, and the stage always shows the clip under it (`previewClip`).
// Every gesture (seek, play, a clip removed, moved or trimmed) goes through
// `sync()`, which works out that clip again and drives the media to it. A
// removed clip therefore cannot keep playing: nothing remembers it.
//
// The media element is reached through `player`, so the rules can be tested
// without a DOM (dev/tests/montage-playback.test.mjs):
//   show(clip | null) -> Promise<boolean>  put this clip on stage (null: none)
//   seek(sourceSec)  play(clip)  pause()  time() -> sourceSec  isEnded()
//   keptFrom(sourceSec) -> sourceSec | null   optional: the next second the
//                                             clip's own cuts keep, null when
//                                             none is left
//
// `mix` (optional, montage-mix.js) plays the sound of every lane at once.
// When it takes the playback (`mix.play` returns true), its clock moves the
// playhead and the media element only follows with the picture; otherwise the
// media element stays the clock, as before.
//   play(projectSec) -> boolean   stop()   time() -> projectSec   running()

import {
  activeClips,
  clipEnd,
  clipProjectTime,
  clipSourceTime,
  findClip,
  findSource,
  previewClip,
  projectDuration,
  trackForClip,
} from './montage-model.js';

// The media and the playhead disagree by less than this: no seek needed.
const DRIFT_SEC = 0.05;
// A clip is over once the media is this close to its out point.
const END_SEC = 0.01;
// A cut skip shorter than this is decoder noise, not a removed passage.
const SKIP_SEC = 0.02;

export function createMontagePlayback({
  montage,
  kind,
  player,
  mix = null,
  now = () => performance.now(),
  onUpdate = () => {},
}) {
  let playing = false;
  // Clip put on stage by the latest sync; `undefined` until the first one,
  // so an empty timeline still shows its empty state once.
  let shownId;
  // Clip picked on the timeline, kept on stage while paused even when an
  // upper layer covers it. It ends when playback starts or the playhead
  // leaves the clip.
  let focusId = null;
  // Each sync takes a ticket; a slower one that finishes after a newer one
  // gives up instead of overriding it.
  let ticket = 0;
  let loading = 0;
  let lastNow = now();
  // Whether the mix took the latest start of the playback.
  let mixing = false;

  function duration() {
    return projectDuration(montage);
  }

  function time() {
    return montage.playhead;
  }

  function setTime(seconds) {
    montage.playhead = Math.max(0, Math.min(Number(seconds) || 0, duration()));
  }

  function activeClip() {
    return shownId ? findClip(montage, shownId) : null;
  }

  // Whether the playhead is inside `clip`, by the model's own rule.
  function insideClip(clip, seconds) {
    return activeClips(montage, seconds).some((candidate) => candidate.id === clip.id);
  }

  // A clip can take the focus only when this editor can show it: same lane
  // family, same source kind, visible. Hiding is about the picture, as in
  // `previewClip`.
  function focusableClip(clip) {
    if (!clip || clip.track !== kind) {
      return false;
    }
    const source = findSource(montage, clip.source);
    if (!source || source.kind !== kind) {
      return false;
    }
    if (kind === 'video') {
      const lane = trackForClip(montage, clip);
      if (clip.hidden || !lane || lane.hidden) {
        return false;
      }
    }
    return true;
  }

  // The focused clip while it still applies: it must exist, stay showable and
  // keep the playhead inside it. The first time one of these fails, the focus
  // is gone for good.
  function focusedClip() {
    if (!focusId) {
      return null;
    }
    const clip = findClip(montage, focusId);
    if (!clip || !focusableClip(clip) || !insideClip(clip, time())) {
      focusId = null;
      return null;
    }
    return clip;
  }

  function emit() {
    onUpdate({ time: time(), playing, clip: activeClip() });
  }

  // Hands the sound to the mix from the playhead. The mix keeps its running
  // pieces when nothing it plays changed, and starts again otherwise.
  function startMix() {
    mixing = Boolean(mix && mix.play(time()));
  }

  function stopMix() {
    if (mix) {
      mix.stop();
    }
    mixing = false;
  }

  function mixClock() {
    return mixing && mix.running();
  }

  // Keeps the picture on the mix clock: the media element drifts on its own.
  function followMix(clip) {
    const wanted = clipSourceTime(clip, time());
    if (Math.abs(player.time() - wanted) > DRIFT_SEC) {
      player.seek(wanted);
    }
  }

  // The instant whose frame the stage shows. The playhead may rest on the very
  // end of the project, where no clip remains: the last frame stays shown.
  function shownTime() {
    return Math.max(0, Math.min(time(), duration() - END_SEC));
  }

  async function sync() {
    const own = ++ticket;
    const at = shownTime();
    // A paused editor keeps the picked clip on stage; during playback the
    // stage follows the layers again.
    const focused = playing ? null : focusedClip();
    const target = previewClip(montage, kind, at, focused ? focused.id : null);
    const targetId = target ? target.id : null;
    if (targetId !== shownId) {
      shownId = targetId;
      player.pause();
      loading += 1;
      let shown;
      try {
        shown = await player.show(target);
      } finally {
        loading -= 1;
      }
      if (own !== ticket) {
        return;
      }
      if (!shown) {
        shownId = null;
        playing = false;
        stopMix();
        emit();
        return;
      }
    }
    if (!target) {
      // A gap between clips plays as black: the clock keeps running in
      // `tick()`. An empty timeline has nothing left to play.
      player.pause();
      if (duration() <= 0) {
        playing = false;
        stopMix();
      } else if (playing) {
        startMix();
      }
      emit();
      return;
    }
    const wanted = clipSourceTime(target, at);
    if (Math.abs(player.time() - wanted) > DRIFT_SEC) {
      player.seek(wanted);
    }
    if (playing) {
      startMix();
      player.play(target);
    }
    emit();
  }

  async function seek(seconds) {
    setTime(seconds);
    await sync();
  }

  // Called after any change of the model: the clip under the playhead may be
  // another one, may have moved, or may be gone.
  async function refresh() {
    setTime(time());
    await sync();
  }

  // A clip picked on the timeline goes on stage, so the tools edit the clip
  // the user chose. The focus keeps a covered clip on stage while the playhead
  // stays inside it. The playhead only moves when it is not already inside the
  // clip, by the model's own `activeClips` rule: after a split the playhead may
  // rest a fraction of a millisecond inside the left piece while the stage
  // already shows the right one. A clip of the other kind keeps its timeline
  // selection but has no stage here.
  async function select(clipId) {
    const clip = findClip(montage, clipId);
    if (!focusableClip(clip)) {
      return;
    }
    // During playback the stage follows the layers: picking a clip does not
    // freeze the preview.
    if (!playing) {
      focusId = clip.id;
    }
    if (!insideClip(clip, time())) {
      await seek(clip.start);
      return;
    }
    await sync();
  }

  // On an empty timeline `sync()` finds nothing to show and stops again.
  async function play() {
    // Starting the playback ends the focus: the stage follows the layers.
    focusId = null;
    if (time() >= duration() - END_SEC) {
      setTime(0);
    }
    playing = true;
    lastNow = now();
    await sync();
  }

  function pause() {
    playing = false;
    player.pause();
    stopMix();
    emit();
  }

  function toggle() {
    if (playing) {
      pause();
      return Promise.resolve();
    }
    return play();
  }

  // Once per animation frame: moves the playhead with the mix, or else with
  // the media (or with the wall clock across a gap), and hands over to the
  // next clip. The mix clock keeps running while the next clip loads.
  async function tick() {
    const current = now();
    const elapsed = Math.max(0, (current - lastNow) / 1000);
    lastNow = current;
    if (!playing || (loading > 0 && !mixClock())) {
      return;
    }
    const clip = activeClip();
    if (mixClock()) {
      setTime(mix.time());
    } else if (clip) {
      let source = player.time();
      const kept = player.keptFrom ? player.keptFrom(source) : source;
      if (kept === null) {
        source = clip.out;
      } else if (kept > source + SKIP_SEC) {
        player.seek(kept);
        source = kept;
      }
      // Past the out point the playhead lands on the clip's end, where the
      // next clip (or a gap) starts.
      const over = player.isEnded() || source >= clip.out - END_SEC;
      setTime(over ? clipEnd(clip) : clipProjectTime(clip, source));
    } else {
      setTime(time() + elapsed);
    }
    if (time() >= duration() - END_SEC) {
      setTime(duration());
      playing = false;
      player.pause();
      stopMix();
      emit();
      return;
    }
    // A clip ending, a gap reaching the next clip or an upper layer starting
    // under the playhead all change what the stage must show.
    const target = previewClip(montage, kind, time());
    if ((target ? target.id : null) !== shownId) {
      await sync();
      return;
    }
    if (target && loading === 0 && mixClock()) {
      followMix(target);
    }
    emit();
  }

  return {
    activeClip,
    isPlaying: () => playing,
    pause,
    play,
    refresh,
    seek,
    select,
    tick,
    time,
    toggle,
  };
}
