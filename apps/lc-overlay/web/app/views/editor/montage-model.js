// Pure model of the montage timeline: sources, clips on several video and audio
// layers, placement rules and the recipe sent to
// `POST /overlay/media-board/compose`.
//
// Kept free of DOM and IPC so the placement rules can be tested with node:test
// (see dev/tests/montage-model.test.mjs). The UI module owns the pixels; this
// module owns the seconds.

export const TRACKS = ['video', 'audio'];
// The compose filter graph accepts up to eight layers per kind: V1..V8 and
// A1..A8. The editor scrolls its lanes, so the old four-lane display limit is
// gone; the server limit is the only one left.
export const MAX_LAYERS = 8;
export const MAX_TRACKS = MAX_LAYERS * TRACKS.length;
export const MIN_CLIP_SEC = 0.05;
// The server refuses a compose whose project lasts less than this
// (`ComposeRecipe::plan` answers "Le montage est vide").
export const MIN_PROJECT_SEC = 0.05;
// The compose job refuses a longer project (`MAX_PROJECT_SEC` in
// `crates/lc-media/src/compose.rs`). The timeline still places and edits a
// longer media: a single whole clip saves through the classic edit, which has
// no length limit, and only the export of a longer montage is blocked
// (`montageTooLong`).
export const MAX_PROJECT_SEC = 3600;
export const MAX_SOURCES = 50;
export const MAX_CLIPS = 50;
// Largest linear gain of a clip the compose server accepts (`MAX_VOLUME` in
// `crates/lc-media/src/compose.rs`). A lane's volume is bounded the same way,
// and the product clip × lane sent in the recipe is clamped to it.
export const MAX_VOLUME = 3;
// A lane name longer than this is cut: the label column is narrow.
const MAX_LANE_LABEL = 24;
// Two edges closer than this are the same instant: a clip butted against
// another one is adjacent, not overlapping.
const EPSILON_SEC = 0.001;
// Two kept times closer than this are the same cut boundary.
const KEPT_EPSILON_SEC = 1e-6;

// Extensions the compose importer accepts (case-insensitive). The server
// checks the file's extension, never the browser's MIME type.
export const MONTAGE_FILE_EXTENSIONS = {
  video: ['mp4', 'mov', 'm4v', 'mkv', 'webm', 'avi'],
  audio: ['mp3', 'wav', 'ogg', 'm4a', 'aac', 'flac', 'opus'],
};

// 'video' or 'audio' for a file a montage can take, null for anything else.
export function montageFileKind(filename) {
  const match = /\.([a-z0-9]+)$/i.exec(String(filename ?? ''));
  if (!match) {
    return null;
  }
  const extension = match[1].toLowerCase();
  if (MONTAGE_FILE_EXTENSIONS.video.includes(extension)) {
    return 'video';
  }
  if (MONTAGE_FILE_EXTENSIONS.audio.includes(extension)) {
    return 'audio';
  }
  return null;
}

let nextClipId = 1;
let nextSourceId = 1;

// Every time of the model sits on the millisecond. The timeline turns pixels
// into seconds such as 1.3095238095238095, and derived times (a trim, a cut, a
// push) would drift into 2.4699999999999998: rounding where times are stored
// keeps the clock and the recipe readable. The recipe carries these exact
// numbers, so the server checks what the model checked.
function ms(value) {
  return Math.round(value * 1000) / 1000;
}

// First out point on the grid that leaves `inSec` at least the minimum length:
// `0.25 - 0.2` is 0.04999... in floating point, one millisecond more is not.
function minimalOut(inSec) {
  const out = ms(inSec + MIN_CLIP_SEC);
  return out - inSec < MIN_CLIP_SEC ? ms(out + 0.001) : out;
}

// The historical editor's recipe is opaque to the model, except for the two
// fields that change the duration: its speed and the ranges it keeps. The
// timeline is real time: a source second kept by the edit lasts
// `1 / (editSpeed * clip.speed)`.

// Speed of the clip's own edit. A missing or unusable value is neutral, as on
// the server (`EditRecipe::plan` defaults to 1).
function editSpeed(clip) {
  const speed = Number(clip && clip.edit && clip.edit.speed);
  return Number.isFinite(speed) && speed > 0 ? speed : 1;
}

// Kept ranges of the clip's own edit, in source seconds. `null` (no edit, or
// no segments) means the whole source; an empty array means none of the
// listed segments is usable, so the edit keeps nothing (the server would
// refuse that recipe).
function editSegments(clip) {
  const raw = clip && clip.edit && clip.edit.segments;
  if (!Array.isArray(raw) || raw.length === 0) {
    return null;
  }
  const segments = [];
  for (const entry of raw) {
    if (!Array.isArray(entry) || entry.length < 2) {
      continue;
    }
    const start = Number(entry[0]);
    const end = Number(entry[1]);
    if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) {
      continue;
    }
    segments.push([Math.max(0, start), end]);
  }
  segments.sort((left, right) => left[0] - right[0]);
  return segments;
}

function keptRanges(clip) {
  return editSegments(clip) ?? [[0, Number.POSITIVE_INFINITY]];
}

// Seconds of [from, to] that the clip's edit keeps. The interval survives the
// cuts, so a gap contributes nothing.
function keptLength(clip, from, to) {
  const low = Math.min(from, to);
  const high = Math.max(from, to);
  if (!(high > low)) {
    return 0;
  }
  let kept = 0;
  for (const [start, end] of keptRanges(clip)) {
    const overlap = Math.min(high, end) - Math.max(low, start);
    if (overlap > 0) {
      kept += overlap;
    }
  }
  return kept;
}

// Speed the clip adds on top of its edit.
function clipOwnSpeed(clip) {
  const own = Number(clip && clip.speed);
  return Number.isFinite(own) && own > 0 ? own : 1;
}

// Source seconds played per timeline second.
function clipRate(clip) {
  return editSpeed(clip) * clipOwnSpeed(clip);
}

// Source seconds played per timeline second, for the mixed preview.
export function clipPlaybackRate(clip) {
  return clipRate(clip);
}

// Speed the clip adds on top of its edit: rendered seconds per timeline second.
export function clipSpeed(clip) {
  return clipOwnSpeed(clip);
}

// Second of the file the clip's edit renders that `sourceSecond` lands on,
// reading forward: the kept source before it, at the edit's speed.
export function clipRenderedTime(clip, sourceSecond) {
  return keptLength(clip, 0, Math.max(0, Number(sourceSecond) || 0)) / editSpeed(clip);
}

// The passages of the source the clip plays, in order: its [in, out] range
// minus what its own edit removed. Each one is [start, end] in source seconds.
export function clipSourceRanges(clip) {
  return keptAhead(clip, clip.in, clip.out);
}

// Kept ranges at or after `from`, clipped to start there and to end at
// `limit` when it is given.
function keptAhead(clip, from, limit = Number.POSITIVE_INFINITY) {
  const ranges = [];
  for (const [start, end] of keptRanges(clip)) {
    const low = Math.max(start, from);
    const high = Math.min(end, limit);
    if (high > low) {
      ranges.push([low, high]);
    }
  }
  return ranges;
}

// Source second reached after `amount` kept seconds from `from`, moving
// forward. `null` when the edit keeps less than that after `from`. At the
// exact end of a kept range, the start of the next one is returned: a cut
// boundary names the first second that is actually kept.
function sourceForward(clip, from, amount, limit) {
  const ranges = keptAhead(clip, from, limit);
  let remaining = amount;
  for (let index = 0; index < ranges.length; index += 1) {
    const [low, high] = ranges[index];
    const length = high - low;
    if (remaining < length - KEPT_EPSILON_SEC) {
      return low + remaining;
    }
    remaining -= length;
    if (remaining <= KEPT_EPSILON_SEC) {
      return index + 1 < ranges.length ? ranges[index + 1][0] : high;
    }
  }
  return null;
}

// Source second before `from` after `amount` kept seconds, moving backwards.
// `null` when the edit keeps less than that before `from`.
function sourceBackward(clip, from, amount) {
  const ranges = [];
  for (const [start, end] of keptRanges(clip)) {
    const high = Math.min(end, from);
    if (high > start) {
      ranges.push([start, high]);
    }
  }
  ranges.reverse();
  let remaining = amount;
  for (const [low, high] of ranges) {
    const length = high - low;
    if (remaining < length - KEPT_EPSILON_SEC) {
      return high - remaining;
    }
    remaining -= length;
    if (remaining <= KEPT_EPSILON_SEC) {
      return low;
    }
  }
  return null;
}

function advanceSource(clip, from, amount) {
  if (amount > 0) {
    return sourceForward(clip, from, amount);
  }
  if (amount < 0) {
    return sourceBackward(clip, from, -amount);
  }
  return from;
}

// A lane: its family and layer, what it shows and sounds (`muted`, `hidden`,
// `solo`, `volume`) and an optional name shown in the timeline ("Micro").
function newTrack(kind, layer, label = '') {
  return { kind, layer, muted: false, hidden: false, solo: false, volume: 1, label: laneLabel(label) };
}

function laneLabel(value) {
  return String(value ?? '').trim().slice(0, MAX_LANE_LABEL);
}

export function createMontage() {
  return {
    sources: [],
    clips: [],
    tracks: [newTrack('video', 0), newTrack('audio', 0)],
    playhead: 0,
    selectedClipId: null,
  };
}

export function trackId(track) {
  return `${track.kind === 'video' ? 'V' : 'A'}${track.layer + 1}`;
}

export function findTrack(montage, kind, layer = 0) {
  return montage.tracks.find((track) => track.kind === kind && track.layer === layer) || null;
}

export function trackForClip(montage, clip) {
  return findTrack(montage, clip.track, clip.layer);
}

// Adds the next lane of `kind`. Each kind has its own layer range: a video can
// never take an audio layer. The eight-layer ceiling per kind matches
// `MAX_LAYERS` in `crates/lc-media/src/compose.rs`; the timeline scrolls, so
// there is no display-related total limit. `label` names the lane.
export function addTrack(montage, kind, { label = '' } = {}) {
  if (!TRACKS.includes(kind)) {
    return null;
  }
  let layer = 0;
  while (findTrack(montage, kind, layer)) {
    layer += 1;
  }
  if (layer >= MAX_LAYERS) {
    return null;
  }
  const track = newTrack(kind, layer, label);
  montage.tracks.push(track);
  return track;
}

// Lanes for files opened together, such as the tracks of a recording: the
// n-th file of a family takes the n-th lane of that family (A1, A2…, or V1,
// V2… for a video), at 0 s, and names it with its `label`. Missing lanes are
// added. Returns one placement `{track, layer, start}` per entry, in order, or
// null for a file the montage cannot take (unknown format, or no lane left
// in its family).
export function placeFileLanes(montage, entries) {
  const next = { video: 0, audio: 0 };
  return Array.from(entries || [], (entry) => {
    const kind = montageFileKind(entry && entry.name);
    if (!kind || next[kind] >= MAX_LAYERS) {
      return null;
    }
    const layer = next[kind];
    next[kind] += 1;
    while (!findTrack(montage, kind, layer)) {
      addTrack(montage, kind);
    }
    findTrack(montage, kind, layer).label = laneLabel(entry.label);
    return { track: kind, layer, start: 0 };
  });
}

// Sets a lane's volume, clamped to [0, MAX_VOLUME] and kept to the
// hundredth (the slider's own step). An unusable value leaves it unchanged.
// Returns the volume the lane now has.
export function setTrackVolume(track, volume) {
  if (Number.isFinite(volume)) {
    track.volume = Math.round(Math.min(MAX_VOLUME, Math.max(0, volume)) * 100) / 100;
  }
  return track.volume;
}

export function setTrackSolo(track, solo) {
  track.solo = Boolean(solo);
  return track.solo;
}

// Linear gain a lane gives its clips' sound: 0 when it is muted, or when
// another lane is soloed and this one is not; its volume otherwise. A solo
// applies across families: soloing a sound lane also silences the video
// lanes' sound.
export function laneGain(montage, track) {
  if (!track || track.muted || soloedOut(montage, track)) {
    return 0;
  }
  return laneVolume(track);
}

// A lane left out by a solo: another lane is soloed (and audible), this one
// is not. A muted solo isolates nothing.
function soloedOut(montage, track) {
  return !track.solo && montage.tracks.some((other) => other.solo && !other.muted);
}

function laneVolume(track) {
  const volume = Number(track && track.volume);
  return Number.isFinite(volume) ? volume : 1;
}

// Whether the recipe sends this clip silenced: its own mute, its lane's mute,
// or another lane's solo. A lane at 0 % is a volume, not a mute.
export function clipMontageMuted(montage, clip) {
  const lane = trackForClip(montage, clip);
  return Boolean(clip.muted || (lane && (lane.muted || soloedOut(montage, lane))));
}

// The gain the recipe sends for a clip: its own volume times its lane's,
// clamped to what the server accepts and kept to the thousandth.
export function clipMontageVolume(montage, clip) {
  const lane = trackForClip(montage, clip);
  const own = Number(clip.volume);
  const gain = (Number.isFinite(own) ? own : 1) * (lane ? laneVolume(lane) : 1);
  return ms(Math.min(MAX_VOLUME, Math.max(0, gain)));
}

// Whether a clip adds sound to the mix: not silenced by itself, its lane or a
// solo, a gain above zero, and an edit that keeps its sound.
function clipSounds(montage, clip) {
  const edit = clip.edit || {};
  if (edit.mute || edit.output === 'gif') {
    return false;
  }
  return !clipMontageMuted(montage, clip) && clipMontageVolume(montage, clip) > 0;
}

// True when the montage mixes the sound of more than one lane. The editor then
// asks the server to normalize the loudness of the render: the sum of several
// tracks has no predictable level, and may clip.
export function mixesSeveralLanes(montage) {
  const lanes = new Set();
  for (const clip of montage.clips) {
    if (clipSounds(montage, clip)) {
      lanes.add(`${clip.track}:${clip.layer}`);
    }
  }
  return lanes.size > 1;
}

// Board item -> montage source. The media URL is signed per item and lives at
// the top level of the item; the media object only carries the kind and the
// duration. Images have no sound or motion to place, so they are refused.
export function sourceFromItem(item) {
  if (!item || !item.mediaUrl) {
    return null;
  }
  const media = item.media || {};
  const kind = media.kind === 'audio' ? 'audio' : media.kind === 'video' ? 'video' : null;
  if (!kind) {
    return null;
  }
  return {
    itemId: String(item.id || ''),
    title: item.title || media.title || 'Média',
    kind,
    durationSec: Number(media.durationSec) || 0,
    mediaUrl: item.mediaUrl,
  };
}

// Adds a media to the bin. Returns the source entry; the same board item can be
// imported twice (two different ranges), it becomes two sources.
export function addSource(montage, source) {
  if (montage.sources.length >= MAX_SOURCES) {
    return null;
  }
  const entry = {
    id: `source-${nextSourceId++}`,
    itemId: String(source.itemId || ''),
    title: String(source.title || 'Média'),
    kind: source.kind === 'audio' ? 'audio' : 'video',
    // Rounded down: a clip must never end after its media.
    durationSec: Math.floor(Math.max(0, Number(source.durationSec) || 0) * 1000) / 1000,
    mediaUrl: String(source.mediaUrl || ''),
  };
  if (!entry.itemId || !entry.mediaUrl) {
    return null;
  }
  montage.sources.push(entry);
  return entry;
}

export function findSource(montage, sourceId) {
  return montage.sources.find((source) => source.id === sourceId) || null;
}

export function findClip(montage, clipId) {
  return montage.clips.find((clip) => clip.id === clipId) || null;
}

// Length of the clip once its edit has kept, sped up and cut the source: the
// timeline is real time, so a cut never leaves a black gap and an edit speed
// of 2 halves the clip.
export function clipDuration(clip) {
  // Same operation order as the server: render the edit, then apply the
  // clip's own speed. Keeping it identical avoids a last-bit difference
  // between the model's lane check and the server's plan.
  return Math.max(0, clipRenderedDuration(clip) / clipOwnSpeed(clip));
}

// Range of the file the edit produces that this clip reads, in rendered
// seconds. The server checks the minimum on it before applying the clip's own
// speed: `kept(in, out) / editSpeed` must stay at least MIN_CLIP_SEC.
export function clipRenderedDuration(clip) {
  return Math.max(0, keptLength(clip, clip.in, clip.out) / editSpeed(clip));
}

export function clipEnd(clip) {
  return clip.start + clipDuration(clip);
}

// Maps a time inside the source file to a time on the project timeline (and
// back) for one clip: the clip plays the kept parts of [in, out] at
// `editSpeed * clip.speed` from `start`.
export function clipProjectTime(clip, sourceSecond) {
  const upto = Math.min(Number(sourceSecond), clip.out);
  const kept = Number.isFinite(upto) && upto > clip.in ? keptLength(clip, clip.in, upto) : 0;
  return clip.start + kept / clipRate(clip);
}

export function clipSourceTime(clip, projectSecond) {
  const total = keptLength(clip, clip.in, clip.out);
  const wanted = Math.min(Math.max((Number(projectSecond) - clip.start) * clipRate(clip), 0), total);
  return sourceForward(clip, clip.in, wanted, clip.out) ?? clip.in;
}

// Whether `clip` still places its whole source as imported: no trim, no
// move, no speed/volume change, not muted or hidden, by itself or by its lane.
// Its per-clip `edit` (crop,
// colours, drawing...) does not count: alone, that is the classic edit of the
// media, which can still replace the original. Anything else is a montage the
// editor exports through the compose job.
export function isWholeSourceClip(montage, clip) {
  const source = findSource(montage, clip && clip.source);
  if (!source || clip.layer !== 0) {
    return false;
  }
  // The lane's own settings (volume, mute, solo, hidden picture) only exist in
  // a montage: the classic edit would drop them.
  const lane = trackForClip(montage, clip);
  if (!lane || lane.hidden || lane.muted || soloedOut(montage, lane) || Math.abs(laneVolume(lane) - 1) > 0.001) {
    return false;
  }
  return (
    Math.abs(clip.start) <= 0.001 &&
    Math.abs(clip.in) <= 0.001 &&
    Math.abs(clip.out - source.durationSec) <= 0.001 &&
    Math.abs(clip.speed - 1) <= 0.001 &&
    Math.abs(clip.volume - 1) <= 0.001 &&
    !clip.muted &&
    !clip.hidden
  );
}

export function projectDuration(montage) {
  return montage.clips.reduce((longest, clip) => Math.max(longest, clipEnd(clip)), 0);
}

// Whether the compose job would refuse the montage for its length.
export function montageTooLong(montage) {
  return projectDuration(montage) > MAX_PROJECT_SEC;
}

export function trackClips(montage, track, layer = 0) {
  return montage.clips
    .filter((clip) => clip.track === track && clip.layer === layer)
    .sort((left, right) => left.start - right.start);
}

// First free position after the last clip of the lane.
export function nextFreeStart(montage, track, layer = 0) {
  return trackClips(montage, track, layer).reduce((end, clip) => Math.max(end, clipEnd(clip)), 0);
}

// True when `clip` can be placed at `start` on the lane without covering
// another clip of that lane. `ignoreId` lets the clip being moved overlap its
// own old position.
export function canPlace(
  montage,
  clip,
  start,
  track = clip.track,
  layer = clip.layer,
  ignoreId = clip.id,
) {
  if (!Number.isFinite(start) || start < 0) {
    return false;
  }
  const end = start + clipDuration(clip);
  return !montage.clips.some((other) => {
    if (other.id === ignoreId || other.track !== track || other.layer !== layer) {
      return false;
    }
    return start < clipEnd(other) - EPSILON_SEC && end > other.start + EPSILON_SEC;
  });
}

// Appends a source to a lane at the first free slot (or at `start` when it is
// free). `outSec` defaults to the whole source.
export function addClip(
  montage,
  { sourceId, track = 'video', layer = 0, start = null, inSec = 0, outSec = null, edit = null },
) {
  const source = findSource(montage, sourceId);
  const lane = findTrack(montage, track, layer);
  if (!source || !lane) {
    return null;
  }
  if (montage.clips.length >= MAX_CLIPS) {
    return null;
  }
  if (track === 'video' && source.kind !== 'video') {
    return null;
  }
  const sourceDuration = source.durationSec;
  const in_ = ms(Math.max(0, Math.min(Number(inSec) || 0, sourceDuration)));
  const out = Math.min(Math.max(minimalOut(in_), ms(Number(outSec) || sourceDuration)), sourceDuration);
  const clip = {
    id: null,
    source: source.id,
    track,
    layer,
    start: ms(start === null ? nextFreeStart(montage, track, layer) : Math.max(0, Number(start) || 0)),
    in: in_,
    out,
    speed: 1,
    volume: 1,
    muted: false,
    hidden: false,
    // The per-clip recipe of the historical editor (`av.js`): crop, drawing,
    // fades, reverse, output. The compose server applies it to this clip only;
    // a clip without one is placed as-is. The model only reads its speed and
    // kept segments.
    edit: edit && typeof edit === 'object' ? structuredClone(edit) : null,
  };
  // Checked on the numbers the server will measure after rendering the edit:
  // this refuses a source without a known duration (the metadata event fills
  // it later) and a range the edit leaves too short.
  if (clipRenderedDuration(clip) < MIN_CLIP_SEC) {
    return null;
  }
  if (!canPlace(montage, clip, clip.start)) {
    return null;
  }
  clip.id = `clip-${nextClipId++}`;
  montage.clips.push(clip);
  montage.selectedClipId = clip.id;
  return clip;
}

// Replaces the per-clip recipe with the one the historical editor just built.
// A null edit removes it, which is what "Réinitialiser" does. The recipe
// changes the clip's length, so an edit that would make it overlap the next
// clip is refused and the model is left untouched.
export function setClipEdit(montage, clipId, edit) {
  const clip = findClip(montage, clipId);
  if (!clip) {
    return false;
  }
  const next = {
    ...clip,
    edit: edit && typeof edit === 'object' ? structuredClone(edit) : null,
  };
  if (clipRenderedDuration(next) < MIN_CLIP_SEC) {
    return false;
  }
  if (!canPlace(montage, next, clip.start)) {
    return false;
  }
  clip.edit = next.edit;
  return true;
}

// Moves a clip to `start`, and optionally to another layer of its own track:
// a clip never changes family, since a sound has no picture for a video lane.
// Refused when the destination is covered: the clip keeps its previous
// position.
export function moveClip(montage, clipId, start, layer = null) {
  const clip = findClip(montage, clipId);
  if (!clip) {
    return false;
  }
  const nextLayer = layer === null ? clip.layer : layer;
  if (!findTrack(montage, clip.track, nextLayer)) {
    return false;
  }
  const at = ms(start);
  if (!canPlace(montage, clip, at, clip.track, nextLayer)) {
    return false;
  }
  clip.start = at;
  clip.layer = nextLayer;
  return true;
}

// Exchanges two clips between their lanes and positions. When the durations
// differ, the overlapping part is pushed right (the lane stays gap-free where
// it already was) instead of overwriting a clip or silently doing nothing.
export function swapClips(montage, firstId, secondId) {
  if (firstId === secondId) {
    return false;
  }
  const first = findClip(montage, firstId);
  const second = findClip(montage, secondId);
  if (!first || !second || first.track !== second.track) {
    return false;
  }
  const lanes = new Set([
    `${first.track}:${first.layer}`,
    `${second.track}:${second.layer}`,
  ]);
  const firstStart = first.start;
  const secondStart = second.start;
  const firstLayer = first.layer;
  const secondLayer = second.layer;
  first.start = secondStart;
  first.layer = secondLayer;
  second.start = firstStart;
  second.layer = firstLayer;

  // Push clips that now overlap the previous one of their lane. A swap of two
  // clips of different lengths therefore inserts the longer one at the other's
  // place and slides what follows, rather than refusing the gesture.
  for (const lane of lanes) {
    const [track, layerText] = lane.split(':');
    const layer = Number(layerText);
    const clips = trackClips(montage, track, layer);
    for (let index = 1; index < clips.length; index += 1) {
      const previous = clips[index - 1];
      if (clips[index].start < clipEnd(previous) - EPSILON_SEC) {
        clips[index].start = ms(clipEnd(previous));
      }
    }
  }
  montage.selectedClipId = second.id;
  return true;
}

// Drags one edge of a clip by `deltaSec` of timeline. The left edge moves the
// start and the in point together, the right edge only the out point. The
// trimmed clip must stay inside its source, keep the minimum length and fit
// on its lane (`canPlace`).
export function trimClip(montage, clipId, edge, deltaSec) {
  const clip = findClip(montage, clipId);
  if (!clip || !Number.isFinite(deltaSec)) {
    return false;
  }
  const source = findSource(montage, clip.source);
  if (!source) {
    return false;
  }
  const step = ms(deltaSec);
  // Dragging an edge moves it by timeline seconds; the source edge follows
  // the kept seconds only, so a cut inside the clip is crossed at once.
  const moved = advanceSource(clip, edge === 'start' ? clip.in : clip.out, step * clipRate(clip));
  if (moved === null) {
    return false;
  }
  const next =
    edge === 'start'
      ? { ...clip, start: ms(clip.start + step), in: ms(moved) }
      : { ...clip, out: ms(moved) };
  if (next.in < 0 || next.out > source.durationSec || next.out <= next.in) {
    return false;
  }
  // The server measures the rendered range, before the clip's own speed.
  if (clipRenderedDuration(next) < MIN_CLIP_SEC) {
    return false;
  }
  if (!canPlace(montage, next, next.start)) {
    return false;
  }
  clip.start = next.start;
  clip.in = next.in;
  clip.out = next.out;
  return true;
}

export function removeClip(montage, clipId) {
  const index = montage.clips.findIndex((clip) => clip.id === clipId);
  if (index === -1) {
    return false;
  }
  montage.clips.splice(index, 1);
  if (montage.selectedClipId === clipId) {
    montage.selectedClipId = null;
  }
  return true;
}

// Splits `clip` at absolute timeline second `atSec`. Returns the new right
// clip, or null when the cut would leave a clip shorter than the minimum.
export function splitClip(montage, clipId, atSec) {
  const clip = findClip(montage, clipId);
  if (!clip || !Number.isFinite(atSec) || montage.clips.length >= MAX_CLIPS) {
    return null;
  }
  // The split point maps through the kept ranges: cutting in an edited clip
  // must not lose or duplicate a kept second.
  const at = ms(atSec);
  const splitIn = ms(clipSourceTime(clip, at));
  const left = { ...clip, out: splitIn };
  const right = { ...clip, start: ms(clip.start + clipDuration(left)), in: splitIn };
  // Both pieces are checked as the server will measure them.
  if (clipRenderedDuration(left) < MIN_CLIP_SEC || clipRenderedDuration(right) < MIN_CLIP_SEC) {
    return null;
  }
  right.id = `clip-${nextClipId++}`;
  clip.out = splitIn;
  montage.clips.push(right);
  montage.selectedClipId = right.id;
  return right;
}

// Splits every clip crossing `atSec`, on all lanes. `splitClip` refuses the
// clips the cut does not cross, as it refuses a cut too close to an edge.
export function splitAt(montage, atSec) {
  return [...montage.clips].map((clip) => splitClip(montage, clip.id, atSec)).filter(Boolean);
}

// Every clip crossing `time`, bottom layer first.
export function activeClips(montage, time) {
  return montage.clips
    .filter(
      (clip) =>
        time >= clip.start - EPSILON_SEC && time < clipEnd(clip) - EPSILON_SEC,
    )
    .sort((left, right) => left.layer - right.layer);
}

// Whether an editor of `kind` can show `clip`: it sits on a lane of its own
// family and reads a source of that kind. Hiding is about the picture: a
// hidden audio lane still sounds.
function previewableClip(montage, clip, kind) {
  const source = findSource(montage, clip.source);
  if (!source || clip.track !== kind || source.kind !== kind) {
    return false;
  }
  const lane = trackForClip(montage, clip);
  return !(kind === 'video' && (clip.hidden || !lane || lane.hidden));
}

// The clip the preview shows at `time` for an editor of `kind`: the topmost
// visible clip of that lane family whose source is of the same kind. The
// editor plays one media element, so a sound placed on an audio lane is not
// what a video editor shows, and a hidden clip or lane shows nothing.
// `activeClips` lists the bottom layer first: the last match is the topmost.
// `preferId` overrides that rule for one clip, so a clip covered by an upper
// layer can still be put on stage: it wins when it is active at `time` and
// visible in this editor, and the usual rule applies otherwise.
export function previewClip(montage, kind, time, preferId = null) {
  const active = activeClips(montage, time);
  if (preferId) {
    const preferred = active.find((clip) => clip.id === preferId);
    if (preferred && previewableClip(montage, preferred, kind)) {
      return preferred;
    }
  }
  let found = null;
  for (const clip of active) {
    if (previewableClip(montage, clip, kind)) {
      found = clip;
    }
  }
  return found;
}

// Builds the `POST /overlay/media-board/compose` body. Unused sources are
// dropped and the clip source indices are remapped. The canvas is not part of
// the recipe: the server takes it from the first video clip. Returns null when
// the montage is empty, a clip is empty or the whole project is shorter than
// the server's minimum (it would refuse it).
export function buildComposePayload(montage, { title = '' } = {}) {
  if (montage.clips.length === 0 || projectDuration(montage) < MIN_PROJECT_SEC) {
    return null;
  }
  for (const clip of montage.clips) {
    if (clipRenderedDuration(clip) < MIN_CLIP_SEC) {
      return null;
    }
  }
  const used = [];
  const indexBySource = new Map();
  for (const clip of montage.clips) {
    const source = findSource(montage, clip.source);
    if (!source) {
      return null;
    }
    if (!indexBySource.has(source.id)) {
      indexBySource.set(source.id, used.length);
      used.push(source);
    }
  }
  const clips = [...montage.clips]
    .sort(
      (left, right) =>
        left.start - right.start ||
        TRACKS.indexOf(left.track) - TRACKS.indexOf(right.track) ||
        left.layer - right.layer,
    )
    .map((clip) => {
      const lane = trackForClip(montage, clip);
      // The lanes' volume, mute and solo are folded into each clip: the
      // server's recipe has no lanes, only clips.
      return {
        source: indexBySource.get(clip.source),
        track: clip.track,
        layer: clip.layer,
        startSec: clip.start,
        inSec: clip.in,
        outSec: clip.out,
        speed: clip.speed,
        volume: clipMontageVolume(montage, clip),
        muted: clipMontageMuted(montage, clip),
        hidden: Boolean(clip.hidden || (lane && lane.hidden)),
        edit: clip.edit || null,
      };
    });
  return {
    title: String(title).trim(),
    sources: used.map((source) => source.itemId),
    // Several lanes mixed together: the server normalizes the loudness of the
    // render and limits its peaks.
    recipe: { clips, normalize: mixesSeveralLanes(montage) },
    mediaKind: clips.some((clip) => clip.track === 'video' && !clip.hidden) ? 'video' : 'audio',
  };
}
