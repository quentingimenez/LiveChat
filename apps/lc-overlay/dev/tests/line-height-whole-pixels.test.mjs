// Board window: every line box is a whole number of pixels. With a 1.45
// factor a 14 px line is 20.3 px, so the content below it sits on a fraction
// of a pixel; at the end of a scroll Chromium then redraws that text half a
// pixel up or down at each repaint of the playback bar, and it shimmers
// (seen at the bottom of the guild settings). The overlay tests run without
// layout, so this pins the stylesheet rules that keep the boxes whole: one
// rounded line height for every element, and a factor (--leading) instead
// of a line height in the other rules.

import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';

const stylesDir = new URL('../../web/app/styles/', import.meta.url);
const read = (name) => readFileSync(new URL(name, stylesDir), 'utf8');
const sheets = readdirSync(stylesDir).filter((name) => name.endsWith('.css'));
const base = read('base.css');

// Declarations of the rules whose selector list is exactly `selectors`.
function rulesFor(css, selectors) {
  const wanted = [...selectors].sort().join(',');
  const rules = [];
  for (const match of css.matchAll(/([^{}]+)\{([^}]*)\}/g)) {
    const list = match[1]
      .replace(/\/\*[\s\S]*?\*\//g, '')
      .split(',')
      .map((part) => part.trim())
      .sort()
      .join(',');
    if (list === wanted) {
      rules.push(match[2]);
    }
  }
  return rules.join('\n');
}

const ROUNDED = /round\(nearest,\s*calc\(var\(--leading\)\s*\*\s*1em\),\s*1px\)/;

test('every element and pseudo-element gets a line height rounded to whole pixels', () => {
  const universal = rulesFor(base, ['*', '::before', '::after']);
  const line = /line-height:\s*([^;]+);/.exec(universal);
  assert.ok(line, 'no line height on *, ::before, ::after');
  assert.match(line[1], ROUNDED);
});

test('the root gives the base factor', () => {
  assert.match(rulesFor(base, [':root']), /--leading:\s*var\(--leading-base\);/);
  assert.match(rulesFor(base, [':root']), /--leading-base:\s*1\.45;/);
});

test('no rule sets a line height that can fall between two pixels', () => {
  // A rule that wants another factor sets --leading; a fixed height in whole
  // pixels and `inherit` (a parent already rounded) stay whole.
  const loose = [];
  for (const name of sheets) {
    const css = read(name);
    for (const match of css.matchAll(/(?<![-\w])line-height:\s*([^;]+);/g)) {
      const value = match[1].trim();
      if (ROUNDED.test(value) || /^\d+px$/.test(value) || value === 'inherit') {
        continue;
      }
      loose.push(`${name}: ${value}`);
    }
  }
  assert.deepEqual(loose, []);
});

test('no height counts lines in em', () => {
  // 2.6em is two 1.3 lines before rounding: 36.4 px, a fraction again.
  const loose = [];
  for (const name of sheets) {
    const css = read(name);
    for (const match of css.matchAll(/(?<![-\w])((?:min-|max-)?height|margin-top|padding-top):\s*([^;]+);/g)) {
      const rest = match[2].replace(new RegExp(ROUNDED.source, 'g'), '');
      if (/\d(?:\.\d+)?em\b/.test(rest)) {
        loose.push(`${name}: ${match[1]}: ${match[2].trim()}`);
      }
    }
  }
  assert.deepEqual(loose, []);
});

test('a settings label is centred on its control with the rounded line height', () => {
  const label = rulesFor(read('settings.css'), ['.settings-label']);
  assert.match(label, /padding-top:\s*calc\(\(var\(--control-h\)\s*-\s*round\(nearest,\s*calc\(var\(--leading\)\s*\*\s*1em\),\s*1px\)\)\s*\/\s*2\)/);
});
