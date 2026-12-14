#!/usr/bin/env node
// Résumé Markdown d'un rapport de couverture, pour la page d'un job de CI.
//
// Chaque composant mesure sa couverture avec l'outil de son écosystème
// (cargo-llvm-cov, `node --test --experimental-test-coverage`, vitest, JaCoCo)
// et publie le rapport complet en artefact. Ce script lit ces rapports (lcov
// ou XML JaCoCo) et écrit sur la sortie standard un résumé commun : totaux des
// lignes, fonctions et branches, fichiers qui laissent le plus de lignes non
// couvertes et, avec `--expect`, fichiers source qu'aucun test ne charge
// (`node --test` ne connaît que les modules importés, qui seraient sinon
// absents du total au lieu d'y compter pour 0 %).
//
// Usage (le job ajoute la sortie à $GITHUB_STEP_SUMMARY) :
//   node scripts/ci/coverage-summary.mjs --title "Rust" --lcov target/llvm-cov/lcov.info
//   node scripts/ci/coverage-summary.mjs --title "Console admin" --lcov apps/lc-admin-web/coverage/lcov.info --root apps/lc-admin-web
//   node scripts/ci/coverage-summary.mjs --title "Overlay JS" --lcov apps/lc-overlay/coverage/lcov.info --expect apps/lc-overlay/web --ext .js
//   node scripts/ci/coverage-summary.mjs --title "Android" --jacoco android/core/build/reports/jacoco/test/jacocoTestReport.xml
//
// Aucun seuil : le script n'échoue que si un rapport manque ou ne contient
// aucun fichier, ce qui trahit une mesure cassée plutôt qu'une couverture basse.

import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { isAbsolute, join, relative, resolve, sep } from 'node:path';
import { pathToFileURL } from 'node:url';

export class CoverageError extends Error {}

const emptyCounter = () => ({ found: 0, hit: 0 });

function addCounter(target, counter) {
  target.found += counter.found;
  target.hit += counter.hit;
}

/**
 * Lit un rapport lcov. Rend une Map chemin → { lines, functions, branches, missed }
 * où `missed` est le nombre de lignes instrumentées jamais exécutées. Les lignes
 * sont celles de LF/LH, que l'outil a comptées lui-même (cargo-llvm-cov y met
 * le total de son propre tableau) ; à défaut, ou si un fichier apparaît dans
 * deux enregistrements, elles sont recomptées sur les DA fusionnés.
 */
export function parseLcov(text, resolvePath = (path) => path) {
  const files = new Map();
  let current = null;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (line.startsWith('SF:')) {
      current = { path: resolvePath(line.slice(3)), da: new Map(), lf: null, lh: null, fnf: 0, fnh: 0, brf: 0, brh: 0, merged: false };
      continue;
    }
    if (current === null) continue;
    if (line === 'end_of_record') {
      mergeLcovRecord(files, current);
      current = null;
      continue;
    }
    const colon = line.indexOf(':');
    if (colon < 0) continue;
    const key = line.slice(0, colon);
    const value = line.slice(colon + 1);
    switch (key) {
      case 'DA': {
        const [lineNo, count] = value.split(',');
        const hits = Number(count);
        current.da.set(lineNo, Math.max(current.da.get(lineNo) ?? 0, Number.isFinite(hits) ? hits : 0));
        break;
      }
      case 'LF': current.lf = Number(value); break;
      case 'LH': current.lh = Number(value); break;
      case 'FNF': current.fnf = Number(value); break;
      case 'FNH': current.fnh = Number(value); break;
      case 'BRF': current.brf = Number(value); break;
      case 'BRH': current.brh = Number(value); break;
      default: break;
    }
  }
  if (current !== null) {
    throw new CoverageError(`rapport lcov tronqué : ${current.path} n'a pas de end_of_record`);
  }
  const result = new Map();
  for (const [path, record] of files) {
    let lines;
    if (record.lf !== null && record.lh !== null && !record.merged) {
      lines = { found: record.lf, hit: record.lh };
    } else if (record.da.size > 0) {
      let hit = 0;
      for (const count of record.da.values()) if (count > 0) hit += 1;
      lines = { found: record.da.size, hit };
    } else {
      lines = { found: record.lf ?? 0, hit: record.lh ?? 0 };
    }
    result.set(path, {
      lines,
      functions: { found: record.fnf, hit: record.fnh },
      branches: { found: record.brf, hit: record.brh },
      missed: lines.found - lines.hit,
    });
  }
  return result;
}

function mergeLcovRecord(files, record) {
  const previous = files.get(record.path);
  if (!previous) {
    files.set(record.path, record);
    return;
  }
  previous.merged = true;
  for (const [lineNo, count] of record.da) {
    previous.da.set(lineNo, Math.max(previous.da.get(lineNo) ?? 0, count));
  }
  previous.fnf = Math.max(previous.fnf, record.fnf);
  previous.fnh = Math.max(previous.fnh, record.fnh);
  previous.brf = Math.max(previous.brf, record.brf);
  previous.brh = Math.max(previous.brh, record.brh);
}

function readCounters(block) {
  const counters = {};
  for (const match of block.matchAll(/<counter\s+type="([A-Z]+)"\s+missed="(\d+)"\s+covered="(\d+)"\s*\/>/g)) {
    const missed = Number(match[2]);
    const covered = Number(match[3]);
    counters[match[1]] = { found: missed + covered, hit: covered };
  }
  return counters;
}

/**
 * Lit un rapport XML JaCoCo, fichier source par fichier source (compteurs
 * LINE, METHOD et BRANCH de chaque <sourcefile>).
 */
export function parseJacoco(xml) {
  const files = new Map();
  for (const pkg of xml.matchAll(/<package\s+name="([^"]*)"\s*>([\s\S]*?)<\/package>/g)) {
    for (const source of pkg[2].matchAll(/<sourcefile\s+name="([^"]*)"\s*>([\s\S]*?)<\/sourcefile>/g)) {
      const counters = readCounters(source[2]);
      const lines = counters.LINE ?? emptyCounter();
      files.set(pkg[1] ? `${pkg[1]}/${source[1]}` : source[1], {
        lines,
        functions: counters.METHOD ?? emptyCounter(),
        branches: counters.BRANCH ?? emptyCounter(),
        missed: lines.found - lines.hit,
      });
    }
  }
  return files;
}

export function totals(files) {
  const total = { lines: emptyCounter(), functions: emptyCounter(), branches: emptyCounter() };
  for (const file of files.values()) {
    addCounter(total.lines, file.lines);
    addCounter(total.functions, file.functions);
    addCounter(total.branches, file.branches);
  }
  return total;
}

/** Pourcentage arrondi au dixième, ou null quand rien n'est instrumenté. */
export function percent(counter) {
  if (counter.found === 0) return null;
  return Math.floor((counter.hit / counter.found) * 1000) / 10;
}

function formatPercent(counter) {
  const value = percent(counter);
  return value === null ? '—' : `${value.toFixed(1)} %`;
}

/** Fichiers sous `dir` portant une des extensions `exts`, en chemins absolus. */
export function listSources(dir, exts) {
  const found = [];
  const walk = (current) => {
    for (const entry of readdirSync(current)) {
      if (entry === 'node_modules') continue;
      const path = join(current, entry);
      if (statSync(path).isDirectory()) walk(path);
      else if (exts.some((ext) => entry.endsWith(ext))) found.push(path);
    }
  };
  walk(dir);
  return found.sort();
}

/**
 * Résumé Markdown. `unloaded` liste les fichiers attendus qu'aucun test n'a
 * chargés ; `display` rend un chemin lisible (relatif au dépôt).
 */
export function renderMarkdown({ title, files, unloaded = [], top = 10, display = (path) => path }) {
  const total = totals(files);
  const out = [];
  out.push(`### Couverture — ${title}`, '');
  out.push('| Mesure | Couvert | Total | Taux |', '| --- | ---: | ---: | ---: |');
  out.push(`| Lignes | ${total.lines.hit} | ${total.lines.found} | ${formatPercent(total.lines)} |`);
  out.push(`| Fonctions | ${total.functions.hit} | ${total.functions.found} | ${formatPercent(total.functions)} |`);
  if (total.branches.found > 0) {
    out.push(`| Branches | ${total.branches.hit} | ${total.branches.found} | ${formatPercent(total.branches)} |`);
  }
  out.push('', `${files.size} fichier(s) mesuré(s).`);

  const gaps = [...files.entries()]
    .filter(([, file]) => file.missed > 0)
    .sort((a, b) => b[1].missed - a[1].missed || display(a[0]).localeCompare(display(b[0])))
    .slice(0, top);
  if (gaps.length > 0) {
    out.push('', `<details><summary>Les ${gaps.length} fichier(s) qui laissent le plus de lignes non couvertes</summary>`, '');
    out.push('| Fichier | Lignes non couvertes | Taux |', '| --- | ---: | ---: |');
    for (const [path, file] of gaps) {
      out.push(`| \`${display(path)}\` | ${file.missed} | ${formatPercent(file.lines)} |`);
    }
    out.push('', '</details>');
  }

  if (unloaded.length > 0) {
    out.push('', `<details><summary>${unloaded.length} fichier(s) source qu'aucun test ne charge (absents du total)</summary>`, '');
    for (const path of unloaded) out.push(`- \`${display(path)}\``);
    out.push('', '</details>');
  }
  out.push('');
  return out.join('\n');
}

export function parseArgs(argv) {
  const options = { lcov: [], jacoco: [], root: '.', expect: null, ext: [], title: null, top: 10 };
  for (let i = 0; i < argv.length; i += 1) {
    const flag = argv[i];
    const value = argv[i + 1];
    const need = () => {
      if (value === undefined || value.startsWith('--')) throw new CoverageError(`${flag} attend une valeur`);
      i += 1;
      return value;
    };
    switch (flag) {
      case '--title': options.title = need(); break;
      case '--lcov': options.lcov.push(need()); break;
      case '--jacoco': options.jacoco.push(need()); break;
      case '--root': options.root = need(); break;
      case '--expect': options.expect = need(); break;
      case '--ext': options.ext.push(...need().split(',').filter(Boolean)); break;
      case '--top': {
        const top = Number(need());
        if (!Number.isInteger(top) || top < 0) throw new CoverageError('--top attend un entier positif');
        options.top = top;
        break;
      }
      default: throw new CoverageError(`option inconnue : ${flag}`);
    }
  }
  if (!options.title) throw new CoverageError('--title est obligatoire');
  if (options.lcov.length + options.jacoco.length === 0) throw new CoverageError('aucun rapport : passer --lcov ou --jacoco');
  if (options.expect && options.ext.length === 0) throw new CoverageError('--expect demande --ext (par exemple --ext .js)');
  return options;
}

export function summarize(argv, cwd = process.cwd()) {
  const options = parseArgs(argv);
  const root = resolve(cwd, options.root);
  const files = new Map();
  const read = (path) => {
    const absolute = resolve(cwd, path);
    if (!existsSync(absolute)) throw new CoverageError(`rapport introuvable : ${path}`);
    return readFileSync(absolute, 'utf8');
  };
  for (const path of options.lcov) {
    const parsed = parseLcov(read(path), (source) => (isAbsolute(source) ? source : resolve(root, source)));
    if (parsed.size === 0) throw new CoverageError(`rapport vide : ${path}`);
    for (const [source, file] of parsed) files.set(source, file);
  }
  for (const path of options.jacoco) {
    const parsed = parseJacoco(read(path));
    if (parsed.size === 0) throw new CoverageError(`rapport vide : ${path}`);
    for (const [source, file] of parsed) files.set(source, file);
  }
  let unloaded = [];
  if (options.expect) {
    const expectDir = resolve(cwd, options.expect);
    if (!existsSync(expectDir)) throw new CoverageError(`dossier introuvable : ${options.expect}`);
    unloaded = listSources(expectDir, options.ext).filter((path) => !files.has(path));
  }
  const display = (path) => {
    if (!isAbsolute(path)) return path;
    const rel = relative(cwd, path);
    return (rel.startsWith('..') ? path : rel).split(sep).join('/');
  };
  return renderMarkdown({ title: options.title, files, unloaded, top: options.top, display });
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    process.stdout.write(summarize(process.argv.slice(2)));
  } catch (error) {
    if (!(error instanceof CoverageError)) throw error;
    console.error(`coverage-summary: ${error.message}`);
    process.exitCode = 1;
  }
}
