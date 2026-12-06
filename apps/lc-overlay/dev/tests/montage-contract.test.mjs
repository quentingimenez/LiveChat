// Montage contract — the JS model and the Rust server must agree on the same
// numbers. Every case of crates/lc-media/tests/fixtures/montage-contract.json
// is built with the model API, then the recipe the editor would send is
// compared with the expected acceptance and duration written in the fixture.
//
// The expected values were computed by hand from the placement rules; nothing
// here runs the model to derive them. `normalize` (default false) is what the
// editor asks for: a loudness-normalized render when several lanes are mixed.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  addClip,
  addSource,
  addTrack,
  buildComposePayload,
  createMontage,
  projectDuration,
} from '../../web/app/views/editor/montage-model.js';

const CONTRACT = new URL(
  '../../../../crates/lc-media/tests/fixtures/montage-contract.json',
  import.meta.url,
);
const cases = JSON.parse(readFileSync(CONTRACT, 'utf8'));

// Adds the lanes a case uses. A layer above the first one must exist before a
// clip can be placed on it; `addTrack` appends the next lane of its kind.
function ensureLane(montage, track, layer) {
  for (let current = 1; current <= layer; current += 1) {
    const exists = montage.tracks.some(
      (candidate) => candidate.kind === track && candidate.layer === current,
    );
    if (!exists) {
      assert.ok(addTrack(montage, track), `la piste ${track} ${current} doit exister`);
    }
  }
}

// Imports the sources of the case, then places every clip on its lane. A clip
// the model refuses is left out: the case then has to be refused as a whole.
function buildMontage(montage, example) {
  const sources = example.sources.map((source, index) => {
    const entry = addSource(montage, {
      itemId: `contract-source-${index}`,
      title: `Contract source ${index}`,
      kind: source.kind,
      durationSec: source.durationSec,
      mediaUrl: `https://overlay.test/contract-${index}.${source.kind === 'audio' ? 'mp3' : 'mp4'}`,
    });
    assert.ok(entry, `la source ${index} doit entrer dans le montage`);
    return entry;
  });
  const clips = example.clips.map((fixture, index) => {
    ensureLane(montage, fixture.track, fixture.layer);
    const clip = addClip(montage, {
      sourceId: sources[fixture.source].id,
      track: fixture.track,
      layer: fixture.layer,
      start: fixture.startSec,
      inSec: fixture.inSec,
      outSec: fixture.outSec,
      edit: fixture.edit,
    });
    // `addClip` always creates a clip at normal speed: the case speed is part
    // of the model state, like a speed change made from the timeline.
    if (clip) {
      clip.speed = fixture.speed;
    }
    return { clip, index };
  });
  return { sources, clips };
}

for (const example of cases) {
  test(`contrat de montage : ${example.name}`, () => {
    const montage = createMontage();
    const { clips } = buildMontage(montage, example);
    const payload = buildComposePayload(montage, { title: example.name });
    // The editor refuses a montage in two places: a clip it cannot hold as
    // written (`addClip` returns null, or widens a too short range to the
    // minimum, so this exact clip never exists), or a recipe it will not send
    // (`buildComposePayload` returns null). Either one is a refusal. An out
    // point past the source end is clamped, like the server does.
    const refused = clips
      .filter(({ clip, index }) => {
        const wanted = example.clips[index];
        const sourceEnd = example.sources[wanted.source].durationSec;
        return (
          clip === null ||
          clip.in !== wanted.inSec ||
          clip.out !== Math.min(wanted.outSec, sourceEnd)
        );
      })
      .map(({ index }) => index);
    const accepted = refused.length === 0 && payload !== null;

    assert.equal(
      accepted,
      example.accepted,
      example.accepted
        ? `le modèle doit accepter ce cas (clips refusés : ${refused.join(', ') || 'aucun'})`
        : 'le modèle doit refuser ce cas',
    );
    if (!example.accepted) {
      return;
    }
    assert.equal(payload.recipe.clips.length, example.clips.length);
    // The Rust side plans the fixture's clips: the recipe the editor sends
    // must carry those same values, or both sides would agree on numbers the
    // server never receives. An out point past the source end is clamped by
    // the editor before sending; the server clamps it too (the fixture keeps
    // the raw value so the Rust side proves its own clamp).
    payload.recipe.clips.forEach((sent, index) => {
      const expected = example.clips[index];
      const sourceEnd = example.sources[expected.source].durationSec;
      for (const field of ['source', 'track', 'layer', 'startSec', 'inSec', 'speed']) {
        assert.equal(sent[field], expected[field], `clip ${index}, ${field}`);
      }
      assert.equal(sent.outSec, Math.min(expected.outSec, sourceEnd), `clip ${index}, outSec`);
      assert.deepEqual(sent.edit ?? null, expected.edit ?? null, `clip ${index}, edit`);
    });
    assert.ok(
      Math.abs(projectDuration(montage) - example.durationSec) <= 1e-3,
      `durée ${projectDuration(montage)}, attendue ${example.durationSec}`,
    );
    // A montage mixing the sound of several lanes asks the server for a
    // normalized render; the Rust side reads the same `normalize` key.
    assert.equal(payload.recipe.normalize, example.normalize ?? false, 'normalize');
  });
}
