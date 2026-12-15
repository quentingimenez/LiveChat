// Protège scripts/ci/coverage-summary.mjs : le résumé de couverture publié par
// les jobs de CI doit rendre les totaux que l'outil a mesurés (lcov de
// cargo-llvm-cov, node --test, vitest ; XML JaCoCo d'Android), compter les
// fichiers source qu'aucun test ne charge, et échouer quand la mesure est
// cassée (rapport absent, vide ou tronqué) plutôt que publier un tableau vide.
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import {
  CoverageError,
  parseArgs,
  parseJacoco,
  parseLcov,
  percent,
  renderMarkdown,
  summarize,
  totals,
} from '../coverage-summary.mjs';

// Deux fichiers : a.js 3 lignes dont 2 exécutées, b.js 2 lignes jamais exécutées.
const LCOV = [
  'TN:',
  'SF:src/a.js',
  'FNF:2',
  'FNH:1',
  'DA:1,4',
  'DA:2,0',
  'DA:3,1',
  'LF:3',
  'LH:2',
  'BRF:4',
  'BRH:3',
  'end_of_record',
  'SF:src/b.js',
  'FNF:1',
  'FNH:0',
  'DA:1,0',
  'DA:2,0',
  'LF:2',
  'LH:0',
  'end_of_record',
  '',
].join('\n');

const JACOCO = `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<report name="core">
  <package name="livechat/share/core">
    <class name="livechat/share/core/Pairing" sourcefilename="Pairing.kt">
      <counter type="LINE" missed="99" covered="99"/>
    </class>
    <sourcefile name="Pairing.kt">
      <line nr="3" mi="0" ci="2" mb="0" cb="0"/>
      <counter type="INSTRUCTION" missed="5" covered="45"/>
      <counter type="BRANCH" missed="1" covered="3"/>
      <counter type="LINE" missed="2" covered="8"/>
      <counter type="METHOD" missed="1" covered="4"/>
    </sourcefile>
    <sourcefile name="Empty.kt">
      <counter type="LINE" missed="3" covered="0"/>
      <counter type="METHOD" missed="1" covered="0"/>
    </sourcefile>
  </package>
  <counter type="LINE" missed="5" covered="8"/>
</report>
`;

test('lcov: every file keeps the line, function and branch counts the tool wrote', () => {
  const files = parseLcov(LCOV);
  assert.deepEqual([...files.keys()], ['src/a.js', 'src/b.js']);
  const a = files.get('src/a.js');
  assert.deepEqual(a.lines, { found: 3, hit: 2 });
  assert.deepEqual(a.functions, { found: 2, hit: 1 });
  assert.deepEqual(a.branches, { found: 4, hit: 3 });
  assert.equal(a.missed, 1);
  assert.equal(files.get('src/b.js').missed, 2);
  assert.deepEqual(totals(files).lines, { found: 5, hit: 2 });
});

test('lcov: LF/LH win over DA, as in the table cargo-llvm-cov prints', () => {
  // cargo-llvm-cov counts lines from its regions: LF can exceed the DA records.
  const files = parseLcov('SF:x.rs\nDA:1,1\nDA:2,0\nLF:5\nLH:3\nend_of_record\n');
  assert.deepEqual(files.get('x.rs').lines, { found: 5, hit: 3 });
});

test('lcov: without LF/LH the lines come from the DA records', () => {
  const files = parseLcov('SF:x.js\nDA:1,1\nDA:2,0\nDA:3,7\nend_of_record\n');
  assert.deepEqual(files.get('x.js').lines, { found: 3, hit: 2 });
});

test('lcov: a file reported twice is merged line by line, not counted twice', () => {
  const text = 'SF:x.js\nDA:1,1\nDA:2,0\nLF:2\nLH:1\nend_of_record\nSF:x.js\nDA:1,0\nDA:2,3\nLF:2\nLH:1\nend_of_record\n';
  const files = parseLcov(text);
  assert.equal(files.size, 1);
  assert.deepEqual(files.get('x.js').lines, { found: 2, hit: 2 });
});

test('lcov: a record without end_of_record is a truncated report', () => {
  assert.throws(() => parseLcov('SF:x.js\nDA:1,1\n'), CoverageError);
});

test('lcov: source paths go through the resolver (relative to the tool root)', () => {
  const files = parseLcov(LCOV, (path) => `/root/${path}`);
  assert.ok(files.has('/root/src/a.js'));
});

test('jacoco: each source file reads its own counters, not the class or report ones', () => {
  const files = parseJacoco(JACOCO);
  assert.deepEqual([...files.keys()], ['livechat/share/core/Pairing.kt', 'livechat/share/core/Empty.kt']);
  const pairing = files.get('livechat/share/core/Pairing.kt');
  assert.deepEqual(pairing.lines, { found: 10, hit: 8 });
  assert.deepEqual(pairing.functions, { found: 5, hit: 4 });
  assert.deepEqual(pairing.branches, { found: 4, hit: 3 });
  const empty = files.get('livechat/share/core/Empty.kt');
  assert.deepEqual(empty.branches, { found: 0, hit: 0 });
  assert.equal(empty.missed, 3);
  // The report-level counter (5 missed / 8 covered) is the sum of the files.
  assert.deepEqual(totals(files).lines, { found: 13, hit: 8 });
});

test('percent: rounded down to a tenth, null when nothing is instrumented', () => {
  assert.equal(percent({ found: 3, hit: 2 }), 66.6);
  assert.equal(percent({ found: 1000, hit: 999 }), 99.9);
  assert.equal(percent({ found: 4, hit: 4 }), 100);
  assert.equal(percent({ found: 0, hit: 0 }), null);
});

test('markdown: totals, biggest gaps first, branches only when measured', () => {
  const md = renderMarkdown({ title: 'Test', files: parseLcov(LCOV) });
  assert.match(md, /^### Couverture — Test$/m);
  assert.match(md, /^\| Lignes \| 2 \| 5 \| 40\.0 % \|$/m);
  assert.match(md, /^\| Fonctions \| 1 \| 3 \| 33\.3 % \|$/m);
  assert.match(md, /^\| Branches \| 3 \| 4 \| 75\.0 % \|$/m);
  assert.match(md, /2 fichier\(s\) mesuré\(s\)\./);
  assert.ok(md.indexOf('`src/b.js` | 2') < md.indexOf('`src/a.js` | 1'), 'the file with the most uncovered lines comes first');

  const noBranches = renderMarkdown({ title: 'T', files: parseLcov('SF:x.js\nDA:1,1\nend_of_record\n') });
  assert.doesNotMatch(noBranches, /Branches/);
  assert.doesNotMatch(noBranches, /non couvertes/, 'a fully covered report lists no gap');
});

test('markdown: --top limits the gap list', () => {
  const md = renderMarkdown({ title: 'T', files: parseLcov(LCOV), top: 1 });
  assert.match(md, /Les 1 fichier\(s\)/);
  assert.doesNotMatch(md, /`src\/a\.js`/);
});

test('arguments: a report, a title and --ext with --expect are required', () => {
  assert.throws(() => parseArgs(['--lcov', 'x']), /--title/);
  assert.throws(() => parseArgs(['--title', 'T']), /aucun rapport/);
  assert.throws(() => parseArgs(['--title', 'T', '--lcov', 'x', '--expect', 'web']), /--ext/);
  assert.throws(() => parseArgs(['--title', 'T', '--lcov']), /attend une valeur/);
  assert.throws(() => parseArgs(['--title', 'T', '--lcov', 'x', '--seuil', '80']), /option inconnue/);
  assert.deepEqual(parseArgs(['--title', 'T', '--lcov', 'a', '--lcov', 'b', '--ext', '.js,.mjs']).ext, ['.js', '.mjs']);
});

test('summarize: relative lcov paths, unloaded sources and repository-relative display', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'coverage-summary-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(join(dir, 'app', 'src', 'nested'), { recursive: true });
  mkdirSync(join(dir, 'app', 'src', 'node_modules'), { recursive: true });
  for (const file of ['a.js', 'b.js', 'nested/never.js', 'node_modules/dep.js', 'notes.md']) {
    writeFileSync(join(dir, 'app', 'src', file), '// source\n');
  }
  mkdirSync(join(dir, 'app', 'coverage'));
  writeFileSync(join(dir, 'app', 'coverage', 'lcov.info'), LCOV);

  const md = summarize(
    ['--title', 'App', '--lcov', 'app/coverage/lcov.info', '--root', 'app', '--expect', 'app/src', '--ext', '.js'],
    dir,
  );
  assert.match(md, /`app\/src\/b\.js` \| 2/);
  assert.match(md, /1 fichier\(s\) source qu'aucun test ne charge/);
  assert.match(md, /^- `app\/src\/nested\/never\.js`$/m);
  assert.doesNotMatch(md, /dep\.js|notes\.md/, 'node_modules and other extensions are not expected sources');
});

test('summarize: a missing or empty report fails instead of publishing nothing', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'coverage-summary-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  assert.throws(() => summarize(['--title', 'T', '--lcov', 'absent.info'], dir), /rapport introuvable/);
  writeFileSync(join(dir, 'empty.info'), 'TN:\n');
  assert.throws(() => summarize(['--title', 'T', '--lcov', 'empty.info'], dir), /rapport vide/);
  writeFileSync(join(dir, 'empty.xml'), '<report name="x"></report>');
  assert.throws(() => summarize(['--title', 'T', '--jacoco', 'empty.xml'], dir), /rapport vide/);
});
