// Protège scripts/ci/install-production-ytdlp.sh : le yt-dlp installé est celui
// dont la version et le SHA-256 sont épinglés dans le Dockerfile, aucun autre
// binaire n'est installé ni même lancé, et une épingle mal formée n'est pas
// téléchargée.
//
// ci-gate lance ce fichier depuis un checkout réduit à la racine et à
// scripts/ci : le test ne lit rien d'autre. Le script tourne dans un arbre
// temporaire, avec un Dockerfile de fixture et un faux curl. Le câblage (épingles
// du vrai Dockerfile, workflows qui passent par le script) est vérifié par
// scripts/release/tests/ProductionYtdlp.Tests.ps1.
import test, { after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const SCRIPT = fileURLToPath(new URL('../install-production-ytdlp.sh', import.meta.url));
const VERSION = '2026.10.26';
const RELEASE = `https://github.com/yt-dlp/yt-dlp/releases/download/${VERSION}/yt-dlp_linux`;
// The script runs on the Linux runners of GitHub Actions.
const linuxOnly = { skip: process.platform === 'win32' && 'bash et coreutils de Linux' };

const sha256 = (text) => createHash('sha256').update(text).digest('hex');
const pinning = (version, hash) =>
  `FROM debian:bookworm-slim\nARG YTDLP_VERSION=${version}\nARG YTDLP_SHA256=${hash}\n`;

// The temporary trees, removed once every test has run.
const roots = [];
after(() => {
  for (const root of roots) rmSync(root, { recursive: true, force: true });
});

// A copy of the script in a temporary tree of its own. Its Dockerfile is
// `dockerfile(hash)`, `hash` being the one of the genuine binary; its curl
// "downloads" that binary, or another one when `tampered`. Both binaries leave
// a mark in `ran` when they run.
function install({ dockerfile, tampered = false }) {
  const root = mkdtempSync(join(tmpdir(), 'ytdlp-'));
  roots.push(root);
  mkdirSync(join(root, 'scripts/ci'), { recursive: true });
  mkdirSync(join(root, 'deploy'));
  mkdirSync(join(root, 'bin'));
  const ran = join(root, 'ran');
  const binary = (says) => `#!/bin/sh\necho "$0" >> "${ran}"\necho ${says}\n`;
  const genuine = binary(VERSION);
  copyFileSync(SCRIPT, join(root, 'scripts/ci/install-production-ytdlp.sh'));
  writeFileSync(join(root, 'deploy/server.Dockerfile'), dockerfile(sha256(genuine)));
  writeFileSync(join(root, 'download'), tampered ? binary('autre') : genuine);
  const curl = join(root, 'bin/curl');
  writeFileSync(
    curl,
    [
      '#!/bin/sh',
      `echo "$@" >> "${join(root, 'curl.log')}"`,
      'while [ "$#" -gt 0 ]; do',
      '  if [ "$1" = "--output" ]; then shift; out="$1"; fi',
      '  shift',
      'done',
      `cat "${join(root, 'download')}" > "$out"`,
      '',
    ].join('\n'),
  );
  chmodSync(curl, 0o755);
  const githubPath = join(root, 'github-path');
  writeFileSync(githubPath, '');
  const dest = join(root, 'tools');
  const env = {
    ...process.env,
    PATH: `${join(root, 'bin')}:${process.env.PATH}`,
    GITHUB_PATH: githubPath,
  };
  const script = join(root, 'scripts/ci/install-production-ytdlp.sh');
  const run = spawnSync('bash', [script, dest], { encoding: 'utf8', env });
  const read = (name) => (existsSync(join(root, name)) ? readFileSync(join(root, name), 'utf8') : '');
  return {
    run,
    dest,
    genuine,
    binary: join(dest, 'yt-dlp'),
    curl: read('curl.log'),
    path: read('github-path'),
    ran: read('ran'),
  };
}

test('le yt-dlp épinglé est téléchargé, vérifié, installé et mis dans le PATH', linuxOnly, () => {
  const done = install({ dockerfile: (hash) => pinning(VERSION, hash) });
  assert.equal(done.run.status, 0, done.run.stderr);
  assert.equal(done.curl.trim().split(' ').at(-1), RELEASE, done.curl);
  assert.equal(readFileSync(done.binary, 'utf8'), done.genuine);
  assert.equal(statSync(done.binary).mode & 0o111, 0o111, 'exécutable');
  assert.equal(done.run.stdout.trim(), VERSION, 'la version installée est affichée');
  assert.equal(done.ran, `${done.binary}\n`, 'seul le binaire installé a tourné, une fois');
  assert.equal(done.path, `${done.dest}\n`);
});

test('un binaire dont le SHA-256 diffère de l’épingle est refusé sans être lancé', linuxOnly, () => {
  const done = install({ dockerfile: (hash) => pinning(VERSION, hash), tampered: true });
  assert.notEqual(done.run.status, 0);
  assert.equal(done.ran, '', 'le binaire téléchargé n’a jamais tourné');
  assert.equal(existsSync(done.binary), false, 'rien d’installé');
  assert.equal(done.path, '', 'rien dans le PATH');
});

test('une version absente ou mal formée n’est pas téléchargée', linuxOnly, () => {
  for (const dockerfile of [
    (hash) => `FROM debian:bookworm-slim\nARG YTDLP_SHA256=${hash}\n`,
    (hash) => pinning('2026.10', hash),
    (hash) => pinning('latest', hash),
    (hash) => pinning(`${VERSION};rm`, hash),
    (hash) => pinning(`${VERSION}\nARG YTDLP_VERSION=2026.10.27`, hash),
  ]) {
    const done = install({ dockerfile });
    const shown = dockerfile('<hash>');
    assert.notEqual(done.run.status, 0, shown);
    assert.match(done.run.stderr, /no yt-dlp version pinned/, shown);
    assert.equal(done.curl, '', shown);
    assert.equal(existsSync(done.binary), false, shown);
  }
});

test('un SHA-256 absent ou mal formé n’est pas téléchargé', linuxOnly, () => {
  for (const dockerfile of [
    () => `FROM debian:bookworm-slim\nARG YTDLP_VERSION=${VERSION}\n`,
    () => pinning(VERSION, 'pas-un-hash'),
    (hash) => pinning(VERSION, hash.toUpperCase()),
    (hash) => pinning(VERSION, `${hash}\nARG YTDLP_SHA256=${hash}`),
  ]) {
    const done = install({ dockerfile });
    const shown = dockerfile('<hash>');
    assert.notEqual(done.run.status, 0, shown);
    assert.match(done.run.stderr, /no yt-dlp SHA-256 pinned/, shown);
    assert.equal(done.curl, '', shown);
    assert.equal(existsSync(done.binary), false, shown);
  }
});
