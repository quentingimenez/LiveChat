// Protects deploy/backup/offsite.sh, the off-site copy run on the host: the
// marker backups/offsite-ok is touched only when the copy of the snapshots, the
// mirror of the media, the check of the newest snapshot and (once a week) the
// restore drill all succeeded. Any failure leaves the marker as it was, so its
// age turns /health's `backup` to "stale" and the outside probe raises the alert.
//
// The real script runs with bash, with fake `docker`, `curl` and `chown` first
// on the PATH: they log their arguments and simulate the failures. Linux only
// (job `versions & release tooling`, step "Test the off-site backup script").
import test, { after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const SCRIPT = fileURLToPath(new URL('./offsite.sh', import.meta.url));
const LATEST = 'livechat-20261211-060000.sqlite';
const SECRET = 'S3CR3T-VALUE';
const fixtures = [];

after(() => {
  for (const dir of fixtures) rmSync(dir, { recursive: true, force: true });
});

function write(path, lines, executable = false) {
  writeFileSync(path, `${lines.join('\n')}\n`);
  if (executable) chmodSync(path, 0o755);
}

function fixture() {
  const dir = mkdtempSync(join(tmpdir(), 'lc-offsite-'));
  fixtures.push(dir);
  for (const sub of ['data/backups', 'data/media', 'bin']) mkdirSync(join(dir, sub), { recursive: true });
  write(join(dir, 'data/backups/livechat-20261210-000000.sqlite'), ['older']);
  write(join(dir, `data/backups/${LATEST}`), ['newest']);
  write(join(dir, 'data/backups/notes.txt'), ['not a snapshot']);
  write(join(dir, 'data/media/clip.mp4'), ['media']);
  write(join(dir, 'rclone.conf'), ['[cloud]', 'type = s3', `secret_access_key = ${SECRET}`]);
  write(
    join(dir, 'bin/docker'),
    [
      '#!/usr/bin/env bash',
      'echo "docker $*" >> "$FAKE_LOG"',
      'case "$1" in',
      '  run)',
      '    [ "$2" = "--rm" ] || exit 0',
      '    args=("$@"); work=""; cmd=""; rest=()',
      '    for ((i = 0; i < ${#args[@]}; i++)); do',
      '      a="${args[$i]}"',
      '      if [ "$a" = "-v" ]; then m="${args[$((i + 1))]}"; case "$m" in *:/work) work="${m%:/work}" ;; esac; fi',
      '      case "$a" in rclone/rclone:*) cmd="${args[$((i + 1))]}"; rest=("${args[@]:$((i + 2))}"); break ;; esac',
      '    done',
      '    if [ -n "${FAKE_RCLONE_FAIL:-}" ] && [ "$cmd" = "$FAKE_RCLONE_FAIL" ]; then exit 1; fi',
      '    if [ "$cmd" = copy ] && [ "${rest[1]:-}" = /work/restore ] && [ "${FAKE_DOWNLOAD_EMPTY:-0}" != 1 ]; then',
      '      mkdir -p "$work/restore"; echo restored > "$work/restore/$(basename "${rest[0]}")"',
      '    fi',
      '    exit 0 ;;',
      '  inspect) echo "ghcr.io/example/livechat-server:9.9.9" ;;',
      'esac',
      'exit 0',
    ],
    true,
  );
  write(
    join(dir, 'bin/curl'),
    [
      '#!/usr/bin/env bash',
      'echo "curl $*" >> "$FAKE_LOG"',
      `if [ "\${FAKE_HEALTH:-ok}" = ok ]; then echo '{"status":"ok","db":"ok"}'; else echo '{"status":"degraded","db":"down"}'; fi`,
    ],
    true,
  );
  write(join(dir, 'bin/chown'), ['#!/usr/bin/env bash', 'echo "chown $*" >> "$FAKE_LOG"'], true);
  return dir;
}

function run(dir, { env = {}, extra = [], remote = 'cloud' } = {}) {
  const log = join(dir, 'calls.log');
  rmSync(log, { force: true });
  const result = spawnSync(
    'bash',
    [SCRIPT, '--data', join(dir, 'data'), '--rclone-config', join(dir, 'rclone.conf'), '--remote', remote, ...extra],
    {
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${join(dir, 'bin')}:${process.env.PATH}`,
        FAKE_LOG: log,
        DRILL_TRIES: '2',
        DRILL_WAIT: '0',
        ...env,
      },
    },
  );
  return {
    code: result.status,
    output: `${result.stdout}${result.stderr}`,
    calls: existsSync(log) ? readFileSync(log, 'utf8') : '',
  };
}

const marker = (dir) => join(dir, 'data/backups/offsite-ok');
const drillStamp = (dir) => join(dir, 'data/backups/.last-drill');

test('a full run copies, mirrors, checks, drills, then touches the marker', () => {
  const dir = fixture();
  const r = run(dir);
  assert.equal(r.code, 0, r.output);
  assert.ok(existsSync(marker(dir)), 'offsite-ok touched');
  assert.ok(existsSync(drillStamp(dir)), 'drill stamp written');
  for (const expected of [
    'copy /data/backups cloud:livechat/db --include livechat-*.sqlite',
    'delete cloud:livechat/db --min-age 30d --include livechat-*.sqlite',
    'sync /data/media cloud:livechat/media --backup-dir cloud:livechat/media-deleted/',
    `check /data/backups cloud:livechat/db --one-way --include ${LATEST}`,
    `copy cloud:livechat/db/${LATEST} /work/restore`,
    'docker inspect --format {{.Config.Image}} LiveChat',
    'docker run -d --name LiveChat-drill -p 127.0.0.1:3002:3000',
    `DATABASE_URL=sqlite:///app/data/${LATEST}`,
    'ghcr.io/example/livechat-server:9.9.9',
    'curl -fsS --max-time 5 http://127.0.0.1:3002/health',
    'docker rm -f LiveChat-drill',
  ]) {
    assert.ok(r.calls.includes(expected), `missing call: ${expected}\n${r.calls}`);
  }
  assert.ok(r.calls.includes(`${join(dir, 'rclone.conf')}:/config/rclone/rclone.conf:ro`), 'config mounted read-only');
  assert.ok(r.calls.includes(`${join(dir, 'data')}:/data:ro`), 'data mounted read-only');
  assert.ok(r.calls.indexOf('sync /data/media') < r.calls.indexOf('docker inspect'), 'drill after the copy');
  const left = readdirSync(join(dir, 'data/backups')).sort();
  assert.deepEqual(left, ['.last-drill', 'livechat-20261210-000000.sqlite', LATEST, 'notes.txt', 'offsite-ok']);
});

test('a failed media copy leaves the marker as it was', () => {
  const dir = fixture();
  write(marker(dir), ['']);
  const old = new Date('2020-01-01T00:00:00Z');
  utimesSync(marker(dir), old, old);
  const r = run(dir, { env: { FAKE_RCLONE_FAIL: 'sync' } });
  assert.notEqual(r.code, 0);
  assert.match(r.output, /OFFSITE FAILED: copy of the media/);
  assert.equal(statSync(marker(dir)).mtimeMs, old.getTime(), 'marker age unchanged');
  assert.ok(!r.calls.includes('docker inspect'), 'no drill after a failed copy');
});

for (const step of ['copy', 'delete', 'check']) {
  test(`a failed rclone ${step} is a failure`, () => {
    const dir = fixture();
    const r = run(dir, { env: { FAKE_RCLONE_FAIL: step } });
    assert.notEqual(r.code, 0, r.output);
    assert.ok(!existsSync(marker(dir)), 'no marker');
  });
}

test('a drill whose server never reports db ok fails and removes its container', () => {
  const dir = fixture();
  const r = run(dir, { env: { FAKE_HEALTH: 'down' } });
  assert.notEqual(r.code, 0);
  assert.match(r.output, /did not start/);
  assert.ok(!existsSync(marker(dir)), 'no marker');
  assert.ok(!existsSync(drillStamp(dir)), 'no drill stamp');
  assert.ok(r.calls.includes('docker rm -f LiveChat-drill'), 'drill container removed');
});

test('a download that brings nothing back fails the drill', () => {
  const dir = fixture();
  const r = run(dir, { env: { FAKE_DOWNLOAD_EMPTY: '1' } });
  assert.notEqual(r.code, 0);
  assert.ok(!existsSync(marker(dir)), 'no marker');
  assert.ok(!r.calls.includes('docker run -d'), 'no server started on nothing');
});

test('a recent drill is not repeated, --drill forces one', () => {
  const dir = fixture();
  write(drillStamp(dir), ['']);
  let r = run(dir);
  assert.equal(r.code, 0, r.output);
  assert.ok(existsSync(marker(dir)), 'marker touched without a drill');
  assert.ok(!r.calls.includes('docker inspect'), 'no drill within the week');
  r = run(dir, { extra: ['--drill'] });
  assert.equal(r.code, 0, r.output);
  assert.ok(r.calls.includes('docker inspect'), '--drill forces the drill');
});

test('a drill older than a week is run again, one of six days is not', () => {
  const dir = fixture();
  write(drillStamp(dir), ['']);
  const day = 24 * 3600 * 1000;
  const sixDays = new Date(Date.now() - 6 * day + 3600 * 1000);
  utimesSync(drillStamp(dir), sixDays, sixDays);
  assert.ok(!run(dir).calls.includes('docker inspect'), 'six days: no drill yet');
  const eightDays = new Date(Date.now() - 8 * day);
  utimesSync(drillStamp(dir), eightDays, eightDays);
  const r = run(dir);
  assert.equal(r.code, 0, r.output);
  assert.ok(r.calls.includes('docker inspect'), 'weekly drill');
});

test('the remote credentials never reach a command line or the output', () => {
  const dir = fixture();
  const r = run(dir, { extra: ['--drill'] });
  assert.equal(r.code, 0, r.output);
  assert.ok(!r.calls.includes(SECRET), 'secret in a command line');
  assert.ok(!r.output.includes(SECRET), 'secret in the output');
});

test('without a snapshot nothing is sent', () => {
  const dir = fixture();
  for (const name of readdirSync(join(dir, 'data/backups'))) {
    if (name.startsWith('livechat-')) rmSync(join(dir, 'data/backups', name));
  }
  const r = run(dir);
  assert.notEqual(r.code, 0);
  assert.match(r.output, /no snapshot/);
  assert.equal(r.calls, '', 'no docker call');
});

test('a remote or container name that could change the commands is refused', () => {
  for (const remote of ['cloud;id', 'cloud:path', '$(id)', 'a b', '']) {
    const dir = fixture();
    const r = run(dir, { remote });
    assert.notEqual(r.code, 0, `remote '${remote}' accepted`);
    assert.equal(r.calls, '', `no docker call for '${remote}'`);
  }
  const dir = fixture();
  const r = run(dir, { extra: ['--container', 'x;id'] });
  assert.notEqual(r.code, 0);
  assert.equal(r.calls, '');
});

test('a missing argument or folder is refused before any call', () => {
  const dir = fixture();
  rmSync(join(dir, 'data/media'), { recursive: true });
  const r = run(dir);
  assert.notEqual(r.code, 0);
  assert.match(r.output, /no media folder/);
  assert.equal(r.calls, '');
  const usage = spawnSync('bash', [SCRIPT, '--data', join(dir, 'data')], { encoding: 'utf8' });
  assert.equal(usage.status, 2, 'usage error');
});
