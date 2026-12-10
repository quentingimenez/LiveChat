// The montage editor's mixed preview reads the bytes of each source with
// fetch() to draw its waveform and play every lane at once. A local file, a
// replay track or a picked file, is read through its object URL (blob:), and
// fetch() answers to the window's connect-src, while the <audio>/<video> of
// the same URL answer to media-src. With blob: in media-src only, the clip
// showed its duration but no waveform and played silent: every track of a
// saved replay opened flat. This file protects that policy, in the stable
// and beta windows, and that an object URL stays readable but never runs.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const CONFIGS = ['tauri.conf.json', 'tauri.beta.conf.json'];

// The WebView's origin on Windows: no `useHttpsScheme`.
const ORIGIN = 'http://tauri.localhost';

// What `URL.createObjectURL(file)` gives in that window.
const LOCAL_FILE = `blob:${ORIGIN}/6f1d3c2a-8b4e-4f7a-9c1d-2e5b7a9f0c13`;

// URLs the editor's media elements play: a local file, a signed board media,
// the dev server, a file of the app itself.
const PLAYED = [
  LOCAL_FILE,
  'https://livechat.example/media/board/clip.flac?sig=abc',
  'http://127.0.0.1:3000/media/board/clip.mp4',
  `${ORIGIN}/sounds/click.mp3`,
];

function csp(name) {
  const config = JSON.parse(readFileSync(new URL(`../../${name}`, import.meta.url), 'utf8'));
  return config.app.security.csp;
}

// directive -> its source list, as the policy writes them.
function directives(policy) {
  const map = new Map();
  for (const part of policy.split(';')) {
    const [name, ...sources] = part.trim().split(/\s+/);
    if (name) {
      map.set(name.toLowerCase(), sources);
    }
  }
  return map;
}

function sourcesOf(policy, directive) {
  const map = directives(policy);
  return map.get(directive) ?? map.get('default-src') ?? [];
}

// Whether `sources` let the window reach `url`, by the rules of CSP 3: an
// object URL matches only the blob: scheme-source, never 'self' nor *.
function allows(sources, url) {
  const target = new URL(url);
  const network = ['http:', 'https:', 'ws:', 'wss:'].includes(target.protocol);
  return sources.some((source) => {
    if (source === "'self'") {
      return network && target.origin === ORIGIN;
    }
    if (source === '*') {
      return network;
    }
    if (/^[a-z][a-z0-9+.-]*:$/i.test(source)) {
      return target.protocol === source.toLowerCase();
    }
    if (/^[a-z][a-z0-9+.-]*:\/\//i.test(source)) {
      return network && target.origin === new URL(source).origin;
    }
    return false;
  });
}

for (const name of CONFIGS) {
  test(`${name} : l'aperçu mixé lit un fichier local par son URL d'objet`, () => {
    const connect = sourcesOf(csp(name), 'connect-src');
    assert.ok(
      allows(connect, LOCAL_FILE),
      `connect-src (${connect.join(' ')}) refuse ${LOCAL_FILE} : une piste de replay s'ouvrirait plate et muette`,
    );
  });

  test(`${name} : tout ce que l'éditeur peut lire, son mix peut le charger`, () => {
    const policy = csp(name);
    const media = sourcesOf(policy, 'media-src');
    const connect = sourcesOf(policy, 'connect-src');
    for (const url of PLAYED.filter((played) => allows(media, played))) {
      assert.ok(allows(connect, url), `media-src lit ${url} mais connect-src ne le charge pas`);
    }
    assert.ok(allows(media, LOCAL_FILE), 'media-src doit lire les fichiers locaux du montage');
  });

  test(`${name} : une URL d'objet se lit mais ne s'exécute jamais`, () => {
    const policy = csp(name);
    assert.equal(allows(sourcesOf(policy, 'script-src'), LOCAL_FILE), false);
    assert.equal(allows(sourcesOf(policy, 'frame-src'), LOCAL_FILE), false);
    assert.equal(allows(sourcesOf(policy, 'object-src'), LOCAL_FILE), false);
  });
}

test('la fenêtre bêta applique la même politique que la stable', () => {
  assert.equal(csp('tauri.beta.conf.json'), csp('tauri.conf.json'));
});
