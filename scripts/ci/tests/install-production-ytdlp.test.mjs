// Protège scripts/ci/install-production-ytdlp.sh : media-ffmpeg et la nightly
// installent le yt-dlp de production, à la version et au SHA-256 épinglés dans
// deploy/server.Dockerfile, refusent tout autre binaire, et passent tous deux
// par ce script plutôt que par le yt-dlp de la distribution.
import test from 'node:test';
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
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO = fileURLToPath(new URL('../../../', import.meta.url));
const SCRIPT = join(REPO, 'scripts/ci/install-production-ytdlp.sh');
const VERSION = '2026.10.26';
const RELEASE = `https://github.com/yt-dlp/yt-dlp/releases/download/${VERSION}/yt-dlp_linux`;
// The script runs on the Linux runners of GitHub Actions.
const linuxOnly = { skip: process.platform === 'win32' && 'bash et coreutils de Linux' };

const FAKE_YTDLP = `#!/bin/sh\necho ${VERSION}\n`;
const sha256 = (text) => createHash('sha256').update(text).digest('hex');

// A copy of the script in a tree of its own, with its Dockerfile and a curl
// that "downloads" `download`, then the run of the script.
function install({ dockerfile, download }) {
  const root = mkdtempSync(join(tmpdir(), 'ytdlp-'));
  mkdirSync(join(root, 'scripts/ci'), { recursive: true });
  mkdirSync(join(root, 'deploy'));
  mkdirSync(join(root, 'bin'));
  copyFileSync(SCRIPT, join(root, 'scripts/ci/install-production-ytdlp.sh'));
  writeFileSync(join(root, 'deploy/server.Dockerfile'), dockerfile);
  writeFileSync(join(root, 'download'), download);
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
  return { run, dest, binary: join(dest, 'yt-dlp'), curl: read('curl.log'), path: read('github-path') };
}

const pinning = (version, hash) => `FROM debian:bookworm-slim\nARG YTDLP_VERSION=${version}\nARG YTDLP_SHA256=${hash}\n`;

test('le yt-dlp épinglé est téléchargé, vérifié, installé et mis dans le PATH', linuxOnly, () => {
  const done = install({ dockerfile: pinning(VERSION, sha256(FAKE_YTDLP)), download: FAKE_YTDLP });
  assert.equal(done.run.status, 0, done.run.stderr);
  assert.equal(done.curl.trim().split(' ').at(-1), RELEASE, done.curl);
  assert.equal(readFileSync(done.binary, 'utf8'), FAKE_YTDLP);
  assert.equal(statSync(done.binary).mode & 0o111, 0o111, 'exécutable');
  assert.equal(done.run.stdout.trim(), VERSION, 'la version installée est affichée');
  assert.equal(done.path, `${done.dest}\n`);
});

test('un binaire dont le SHA-256 diffère de l’épingle est refusé', linuxOnly, () => {
  const done = install({
    dockerfile: pinning(VERSION, sha256(FAKE_YTDLP)),
    download: '#!/bin/sh\necho autre\n',
  });
  assert.notEqual(done.run.status, 0);
  assert.equal(existsSync(done.binary), false, 'rien d’installé');
  assert.equal(done.path, '', 'rien dans le PATH');
});

test('sans version ni SHA-256 épinglés, rien n’est téléchargé', linuxOnly, () => {
  for (const dockerfile of [
    `FROM debian:bookworm-slim\nARG YTDLP_SHA256=${sha256(FAKE_YTDLP)}\n`,
    `FROM debian:bookworm-slim\nARG YTDLP_VERSION=${VERSION}\n`,
    pinning(VERSION, 'pas-un-hash'),
  ]) {
    const done = install({ dockerfile, download: FAKE_YTDLP });
    assert.notEqual(done.run.status, 0, dockerfile);
    assert.match(done.run.stderr, /no yt-dlp (version|SHA-256) pinned/);
    assert.equal(done.curl, '', dockerfile);
    assert.equal(existsSync(done.binary), false, dockerfile);
  }
});

test('le Dockerfile épingle les deux valeurs que le script lit', () => {
  const dockerfile = readFileSync(join(REPO, 'deploy/server.Dockerfile'), 'utf8');
  assert.match(dockerfile, /^ARG YTDLP_VERSION=\d{4}\.\d{2}\.\d{2}(\.\d+)?\r?$/m);
  assert.match(dockerfile, /^ARG YTDLP_SHA256=[0-9a-f]{64}\r?$/m);
});

test('media-ffmpeg et la nightly installent yt-dlp par ce script, pas par apt', () => {
  const step = 'bash scripts/ci/install-production-ytdlp.sh "$RUNNER_TEMP/yt-dlp"';
  for (const workflow of ['media-ffmpeg.yml', 'verification-nightly.yml']) {
    const text = readFileSync(join(REPO, '.github/workflows', workflow), 'utf8');
    assert.ok(text.includes(step), `${workflow} lance le script`);
    for (const line of text.split(/\r?\n/).filter((line) => line.includes('apt-get install'))) {
      assert.doesNotMatch(line, /\byt-dlp\b/, `${workflow} : ${line.trim()}`);
    }
  }
});
