// Montage model under random edit sequences.
//
// Each run applies a few dozen random operations (import, add, move, swap,
// trim, cut, delete, lane toggles) with values drawn around the edges where
// placement rules hesitate: clip boundaries, +/- one millisecond, the minimum
// length, the project limit, negative and non-finite numbers. After every
// operation the invariants below must hold, and a refused operation must
// leave the montage untouched.
//
// The recipe is also checked against the rules the server applies before
// rendering (`ComposeRecipe::plan` in crates/lc-media/src/compose.rs): a
// montage the editor accepts must never be refused at export. The one
// exception is the project's length: the timeline places a media longer than
// the server's hour, and `montageTooLong` must then flag exactly the montages
// the server would refuse for it (the editor blocks their export).
//
// Runs are seeded: a failure prints the seed and the operation log, and
// `MONTAGE_PROPERTY_SEED=<seed>` replays it. `MONTAGE_PROPERTY_RUNS` raises the
// number of runs for a longer local search.

import assert from 'node:assert/strict';
import test from 'node:test';

import {
  MAX_CLIPS,
  MAX_LAYERS,
  MAX_PROJECT_SEC,
  MAX_SOURCES,
  MIN_CLIP_SEC,
  TRACKS,
  addClip,
  addSource,
  addTrack,
  buildComposePayload,
  clipDuration,
  clipEnd,
  clipRenderedDuration,
  createMontage,
  findSource,
  findTrack,
  montageTooLong,
  moveClip,
  previewClip,
  removeClip,
  setClipEdit,
  splitAt,
  splitClip,
  swapClips,
  trimClip,
} from '../../web/app/views/editor/montage-model.js';

const RUNS = Number(process.env.MONTAGE_PROPERTY_RUNS) || 400;
// One run in ten is long enough to fill the montage up to its clip limit.
const stepsFor = (seed) => (seed % 10 === 0 ? 500 : 100);
const FIRST_SEED = Number(process.env.MONTAGE_PROPERTY_SEED) || 1;
// Tolerances of the model and of the server (`OVERLAP_EPSILON_SEC`).
const EPSILON_SEC = 0.001;
const FLOAT_SLACK = 1e-9;
// Server-side bounds the editor must respect (compose.rs).
const SERVER = {
  maxLayers: 8,
  minSpeed: 0.25,
  maxSpeed: 4,
  maxVolume: 3,
  durationToleranceSec: 0.5,
};

// mulberry32: small, fast and good enough to explore a state space.
function random(seed) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let value = state;
    value = Math.imul(value ^ (value >>> 15), value | 1);
    value ^= value + Math.imul(value ^ (value >>> 7), value | 61);
    return ((value ^ (value >>> 14)) >>> 0) / 4294967296;
  };
}

function generator(seed) {
  const next = random(seed);
  const int = (max) => Math.floor(next() * max);
  const pick = (values) => values[int(values.length)];
  const chance = (ratio) => next() < ratio;
  const EDGE_OFFSETS = [0, 0.0005, -0.0005, 0.001, -0.001, 0.0015, -0.0015, 0.05, -0.05, 0.0499, 0.0501];

  // A timeline second near something that matters.
  function time(montage) {
    const edges = montage.clips.flatMap((clip) => [clip.start, clipEnd(clip)]);
    const roll = next();
    if (roll < 0.45 && edges.length > 0) {
      return pick(edges) + pick(EDGE_OFFSETS);
    }
    if (roll < 0.7) {
      return int(30);
    }
    if (roll < 0.9) {
      return Math.round(next() * 30 * 10_000) / 10_000;
    }
    return pick([-1, -0.0005, Number.NaN, Number.POSITIVE_INFINITY, MAX_PROJECT_SEC - 1, MAX_PROJECT_SEC - 0.05, MAX_PROJECT_SEC]);
  }

  function delta() {
    const roll = next();
    if (roll < 0.4) {
      return pick(EDGE_OFFSETS) + pick([0, 1, -1, 2.5, -2.5]);
    }
    if (roll < 0.95) {
      return Math.round((next() * 20 - 10) * 1000) / 1000;
    }
    return pick([Number.NaN, Number.POSITIVE_INFINITY, -MAX_PROJECT_SEC, MAX_PROJECT_SEC]);
  }

  // A per-clip edit as the historical editor builds it: a random speed and up
  // to three kept ranges inside the source. The ranges are wide enough for the
  // server's `EditRecipe::plan` (0.1 s kept, 0.01 s per range).
  function editFor(source) {
    if (!source || chance(0.35)) {
      return null;
    }
    const speed = pick([0.25, 0.5, 1, 1.5, 2, 4]);
    const count = int(4);
    const duration = source.durationSec;
    if (count === 0 || duration < 0.3) {
      return { speed, segments: [] };
    }
    const slot = duration / (count * 2);
    const segments = [];
    for (let index = 0; index < count; index += 1) {
      segments.push([
        Math.round((slot * index * 2 + slot * 0.1) * 1e6) / 1e6,
        Math.round((slot * index * 2 + slot * 0.9) * 1e6) / 1e6,
      ]);
    }
    return { speed, segments };
  }

  function clipId(montage) {
    if (montage.clips.length === 0 || chance(0.05)) {
      return 'clip-missing';
    }
    return pick(montage.clips).id;
  }

  // One operation as the editor would call it: [label, run(montage) -> result].
  function operation(montage) {
    const roll = int(100);
    if (roll < 6 || montage.sources.length === 0) {
      const kind = pick(['video', 'audio']);
      const durationSec = pick([0, 0.05, 0.1, 1, 2.5, 7.3, 20, MAX_PROJECT_SEC, Math.round(next() * 40 * 1000) / 1000]);
      const input = { itemId: `item-${int(5)}`, title: 'Média', kind, durationSec, mediaUrl: 'https://overlay.test/m' };
      return [`addSource ${JSON.stringify(input)}`, () => addSource(montage, input)];
    }
    if (roll < 10) {
      const kind = pick(['video', 'audio', 'image']);
      return [`addTrack ${kind}`, () => addTrack(montage, kind)];
    }
    if (roll < 46) {
      const source = montage.sources.length > 0 ? pick(montage.sources) : null;
      const input = {
        sourceId: source ? source.id : 'source-missing',
        track: pick(TRACKS),
        layer: int(3),
        // Mostly appended after the lane (butted clips), else near an edge.
        start: chance(0.5) ? null : time(montage),
        inSec: chance(0.5) ? 0 : delta(),
        // Mostly a short range: a whole one-hour source fills its lane.
        outSec: chance(0.2) ? null : Math.abs(delta()) + pick([0.05, 0.5, 3]),
        edit: editFor(source),
      };
      return [`addClip ${JSON.stringify(input)}`, () => addClip(montage, input)];
    }
    if (roll < 57) {
      const id = clipId(montage);
      const start = time(montage);
      const layer = chance(0.6) ? null : int(3);
      return [`moveClip ${id} ${start} ${layer}`, () => moveClip(montage, id, start, layer)];
    }
    if (roll < 63) {
      const first = clipId(montage);
      const second = clipId(montage);
      return [`swapClips ${first} ${second}`, () => swapClips(montage, first, second)];
    }
    if (roll < 75) {
      const id = clipId(montage);
      const edge = pick(['start', 'end']);
      const by = delta();
      return [`trimClip ${id} ${edge} ${by}`, () => {
        // Dragging one edge never moves the other one.
        const clip = montage.clips.find((candidate) => candidate.id === id);
        const fixed = clip && (edge === 'start' ? clipEnd(clip) : clip.start);
        // An edited clip moves its source edge by kept seconds, which are then
        // rounded to the millisecond: the other edge can drift by less than
        // one source millisecond once the rate is applied.
        const editSpeed = Number(clip && clip.edit && clip.edit.speed);
        const rate =
          (Number.isFinite(editSpeed) && editSpeed > 0 ? editSpeed : 1) *
          (clip && clip.speed > 0 ? clip.speed : 1);
        const tolerance = FLOAT_SLACK + (clip && clip.edit ? EPSILON_SEC / rate : 0);
        const trimmed = trimClip(montage, id, edge, by);
        if (trimmed) {
          const now = edge === 'start' ? clipEnd(clip) : clip.start;
          assert.ok(
            Math.abs(now - fixed) <= tolerance,
            `rogner ${edge} a déplacé l’autre bord (${fixed} -> ${now}, tolérance ${tolerance})`,
          );
        }
        return trimmed;
      }];
    }
    if (roll < 83) {
      const id = clipId(montage);
      const at = time(montage);
      return [`splitClip ${id} ${at}`, () => splitClip(montage, id, at)];
    }
    if (roll < 87) {
      const at = time(montage);
      return [`splitAt ${at}`, () => splitAt(montage, at)];
    }
    if (roll < 91) {
      const id = clipId(montage);
      return [`removeClip ${id}`, () => removeClip(montage, id)];
    }
    if (roll < 95) {
      const id = clipId(montage);
      const clip = montage.clips.find((candidate) => candidate.id === id) || null;
      const source = clip ? findSource(montage, clip.source) : null;
      const edit = pick([null, { crop: { x: 0.1 } }, 'crop', editFor(source)]);
      return [`setClipEdit ${id} ${JSON.stringify(edit)}`, () => setClipEdit(montage, id, edit)];
    }
    // Lane and clip toggles the timeline writes directly.
    const target = chance(0.5) || montage.clips.length === 0 ? pick(montage.tracks) : pick(montage.clips);
    const field = pick(['hidden', 'muted']);
    return [`toggle ${target.id || `${target.kind}:${target.layer}`} ${field}`, () => {
      target[field] = !target[field];
      return true;
    }];
  }

  return { operation, time };
}

function refused(result) {
  return result === false || result === null || (Array.isArray(result) && result.length === 0);
}

function checkModel(montage) {
  const clipIds = new Set();
  for (const clip of montage.clips) {
    assert.ok(!clipIds.has(clip.id), `identifiant de clip en double ${clip.id}`);
    clipIds.add(clip.id);
    const source = findSource(montage, clip.source);
    assert.ok(source, `${clip.id} sans source`);
    assert.ok(findTrack(montage, clip.track, clip.layer), `${clip.id} sur une piste absente`);
    if (clip.track === 'video') {
      assert.equal(source.kind, 'video', `${clip.id} : un son sur une piste vidéo`);
    }
    for (const field of ['start', 'in', 'out', 'speed', 'volume']) {
      assert.ok(Number.isFinite(clip[field]), `${clip.id}.${field} = ${clip[field]}`);
    }
    for (const field of ['start', 'in', 'out']) {
      assert.equal(Math.round(clip[field] * 1000) / 1000, clip[field], `${clip.id}.${field} hors de la milliseconde`);
    }
    assert.ok(clip.start >= 0, `${clip.id} commence avant zéro`);
    assert.ok(clip.in >= 0, `${clip.id} commence avant sa source`);
    assert.ok(clip.out <= source.durationSec + FLOAT_SLACK, `${clip.id} dépasse sa source`);
    assert.ok(
      clipRenderedDuration(clip) >= MIN_CLIP_SEC - FLOAT_SLACK,
      `${clip.id} plus court que le minimum rendu`,
    );
    assert.ok(clip.edit === null || typeof clip.edit === 'object', `${clip.id} : recette invalide`);
  }
  assert.ok(montage.clips.length <= MAX_CLIPS);
  assert.ok(montage.sources.length <= MAX_SOURCES);
  assert.equal(new Set(montage.sources.map((source) => source.id)).size, montage.sources.length);
  for (const track of montage.tracks) {
    assert.ok(track.layer < MAX_LAYERS);
    const lane = montage.clips
      .filter((clip) => clip.track === track.kind && clip.layer === track.layer)
      .sort((left, right) => left.start - right.start);
    for (let index = 1; index < lane.length; index += 1) {
      assert.ok(
        lane[index].start >= clipEnd(lane[index - 1]) - EPSILON_SEC - FLOAT_SLACK,
        `${lane[index - 1].id} et ${lane[index].id} se chevauchent`,
      );
    }
  }
  assert.ok(montage.selectedClipId === null || clipIds.has(montage.selectedClipId), 'sélection orpheline');
}

function checkPreview(montage, time) {
  for (const kind of TRACKS) {
    const shown = previewClip(montage, kind, time);
    const candidates = montage.clips.filter((clip) => {
      const lane = findTrack(montage, clip.track, clip.layer);
      const visible = kind === 'audio' || !(clip.hidden || lane.hidden);
      return (
        clip.track === kind &&
        findSource(montage, clip.source).kind === kind &&
        visible &&
        time >= clip.start - EPSILON_SEC &&
        time < clipEnd(clip) - EPSILON_SEC
      );
    });
    if (candidates.length === 0) {
      assert.equal(shown, null, `preview ${kind} à ${time} : rien ne devrait être montré`);
    } else {
      const top = Math.max(...candidates.map((clip) => clip.layer));
      assert.ok(shown && candidates.includes(shown), `preview ${kind} à ${time} : clip manquant`);
      assert.equal(shown.layer, top, `preview ${kind} à ${time} : pas le calque du dessus`);
    }
  }
}

// The checks of `ComposeRecipe::plan`, on the payload as sent.
// The server's measure of a clip's rendered range, written again here from
// `EditRecipe::plan` and `project_clip_onto_render` instead of calling the
// model: kept seconds of [in, out] (the whole source without segments),
// divided by the edit speed (1 when missing).
function serverRenderedLength(inSec, outSec, edit) {
  const segments = edit && Array.isArray(edit.segments) && edit.segments.length > 0 ? edit.segments : [[0, Infinity]];
  let kept = 0;
  for (const [start, end] of segments) {
    kept += Math.max(0, Math.min(outSec, end) - Math.max(inSec, start));
  }
  const speed = edit && Number.isFinite(edit.speed) && edit.speed > 0 ? edit.speed : 1;
  return kept / speed;
}

function checkServerContract(montage) {
  const payload = buildComposePayload(montage, { title: ' Montage ' });
  if (montage.clips.length === 0) {
    assert.equal(payload, null);
    return;
  }
  assert.ok(payload, 'un montage non vide doit avoir une recette');
  const { clips } = payload.recipe;
  assert.equal(clips.length, montage.clips.length);
  assert.ok(clips.length <= MAX_CLIPS);
  assert.ok(payload.sources.length > 0);
  const used = new Set(clips.map((clip) => clip.source));
  assert.equal(used.size, payload.sources.length, 'une source envoyée sans clip');
  const sourcesByIndex = [...new Set(montage.clips.map((clip) => clip.source))];
  const ranges = new Map();
  const tooLong = montageTooLong(montage);
  let projectEnd = 0;
  for (const clip of clips) {
    assert.ok(Number.isInteger(clip.source) && clip.source < payload.sources.length);
    const source = findSource(montage, sourcesByIndex[clip.source]);
    for (const field of ['startSec', 'inSec', 'outSec', 'speed', 'volume']) {
      assert.ok(Number.isFinite(clip[field]), `recette : ${field} invalide`);
    }
    assert.ok(clip.startSec >= 0, 'recette : début négatif');
    assert.ok(clip.layer < SERVER.maxLayers, 'recette : calque hors limite');
    assert.ok(clip.inSec >= 0, 'recette : entrée négative');
    assert.ok(clip.speed >= SERVER.minSpeed && clip.speed <= SERVER.maxSpeed, 'recette : vitesse');
    assert.ok(clip.volume >= 0 && clip.volume <= SERVER.maxVolume, 'recette : volume');
    assert.ok(source.durationSec > 0, 'recette : source sans durée');
    assert.ok(clip.outSec > clip.inSec, 'recette : sortie avant entrée');
    const out = Math.min(clip.outSec, source.durationSec + SERVER.durationToleranceSec, Math.max(source.durationSec, clip.inSec));
    // The renderer applies the clip's edit first and keeps the clip's own
    // speed: the server checks the rendered range, not the raw source range.
    const rendered = serverRenderedLength(clip.inSec, out, clip.edit);
    assert.ok(
      rendered >= MIN_CLIP_SEC - FLOAT_SLACK,
      `recette : clip rendu de ${rendered} s refusé par le serveur`,
    );
    if (clip.track === 'video') {
      assert.equal(source.kind, 'video', 'recette : son sur piste vidéo');
    }
    const end = clip.startSec + rendered / clip.speed;
    projectEnd = Math.max(projectEnd, end);
    if (!tooLong) {
      assert.ok(end <= MAX_PROJECT_SEC, `recette : fin à ${end} s refusée par le serveur, montage non signalé trop long`);
    }
    const key = `${clip.track}:${clip.layer}`;
    ranges.set(key, [...(ranges.get(key) || []), [clip.startSec, end]]);
  }
  if (tooLong) {
    assert.ok(projectEnd > MAX_PROJECT_SEC - FLOAT_SLACK, `montage de ${projectEnd} s bloqué alors que le serveur l’accepte`);
  }
  for (const [key, lane] of ranges) {
    lane.sort((left, right) => left[0] - right[0]);
    for (let index = 1; index < lane.length; index += 1) {
      // Same tolerance as the model's lane check: an overlap of one
      // millisecond is adjacency, and floating noise must not turn it into a
      // refused montage.
      assert.ok(
        !(lane[index][0] < lane[index - 1][1] - EPSILON_SEC - FLOAT_SLACK),
        `recette : chevauchement sur ${key} (${lane[index - 1][1]} > ${lane[index][0]}), refusé par le serveur`,
      );
    }
  }
}

function run(seed) {
  const montage = createMontage();
  const { operation, time } = generator(seed);
  const log = [];
  for (let step = 0; step < stepsFor(seed); step += 1) {
    const [label, apply] = operation(montage);
    log.push(label);
    const before = JSON.stringify(montage);
    let result;
    try {
      result = apply();
      if (refused(result) && !label.startsWith('toggle')) {
        assert.equal(JSON.stringify(montage), before, 'une opération refusée a modifié le montage');
      }
      checkModel(montage);
      checkPreview(montage, time(montage));
      checkServerContract(montage);
    } catch (error) {
      throw new Error(`graine ${seed}, étape ${step} : ${error.message}\n${log.join('\n')}`, {
        cause: error,
      });
    }
  }
}

test('aucune suite d’éditions ne casse le modèle ni la recette envoyée au serveur', () => {
  for (let seed = FIRST_SEED; seed < FIRST_SEED + RUNS; seed += 1) {
    run(seed);
  }
});

test('le générateur atteint vraiment les cas limites', () => {
  // Guards the test itself: if the generator stopped producing crowded lanes,
  // butted clips or refusals, the property above would pass vacuously. Counted
  // over every step, as the property is checked after every step.
  let butted = 0;
  let refusals = 0;
  let accepted = 0;
  let crowded = 0;
  let tooLong = 0;
  for (let seed = 1; seed <= 50; seed += 1) {
    const montage = createMontage();
    const { operation } = generator(seed);
    for (let step = 0; step < stepsFor(seed); step += 1) {
      const [label, apply] = operation(montage);
      const result = apply();
      if (!label.startsWith('toggle')) {
        if (refused(result)) {
          refusals += 1;
        } else {
          accepted += 1;
        }
      }
      crowded = Math.max(crowded, montage.clips.length);
      tooLong += montageTooLong(montage) ? 1 : 0;
      butted += montage.clips.filter((clip) =>
        montage.clips.some(
          (other) =>
            other !== clip &&
            other.track === clip.track &&
            other.layer === clip.layer &&
            Math.abs(other.start - clipEnd(clip)) <= EPSILON_SEC,
        ),
      ).length;
    }
  }
  const stats = JSON.stringify({ accepted, refusals, butted, crowded, tooLong });
  assert.ok(accepted > 500, stats);
  assert.ok(refusals > 500, stats);
  assert.ok(butted > 500, stats);
  assert.equal(crowded, MAX_CLIPS, stats);
  // Montages past the server's hour, where the export is blocked.
  assert.ok(tooLong > 50, stats);
});
