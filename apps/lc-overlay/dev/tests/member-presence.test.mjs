// Protects the online indicator of the admin members and devices lists: who
// counts as online, the wording shown, and the fact that being online is
// visible (dot on the avatar, green label) and not only written in the same
// grey as a date.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { memberPresence } from '../../web/app/core/member-presence.js';

const read = (relative) => readFileSync(new URL(`../../web/app/${relative}`, import.meta.url), 'utf8');
const css = read('styles/admin.css');
const adminJs = read('views/admin.js').replaceAll('\r\n', '\n');

const now = Date.now();
const twoHoursAgo = new Date(now - 2 * 3600000).toISOString();

// Body of the first rule whose selector list contains exactly `selector`.
function ruleBody(selector) {
  for (const match of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    const selectors = match[1].replace(/\/\*[\s\S]*?\*\//g, '').split(',').map((part) => part.trim());
    if (selectors.includes(selector)) {
      return match[2];
    }
  }
  return assert.fail(`no rule for ${selector}`);
}

test('a connected member is online', () => {
  const presence = memberPresence({ connected: true, lastSeenAt: twoHoursAgo });
  assert.deepEqual(presence, { online: true, label: 'En ligne' });
});

test('a disconnected member is offline and shows when they were last seen', () => {
  const presence = memberPresence({ connected: false, lastSeenAt: twoHoursAgo });
  assert.equal(presence.online, false);
  assert.match(presence.label, /2\s*h/);
});

test('a member who never connected, or whose state is missing, is never online', () => {
  for (const member of [{ connected: false, lastSeenAt: null }, { lastSeenAt: null }, {}]) {
    const presence = memberPresence(member);
    assert.equal(presence.online, false);
    assert.notEqual(presence.label, 'En ligne');
    assert.ok(presence.label.length > 0);
  }
});

test('the guild cut on this device explains the offline state, for oneself only', () => {
  const self = { connected: false, isSelf: true, lastSeenAt: twoHoursAgo };
  assert.deepEqual(memberPresence(self, { selfMuted: true }), { online: false, label: 'Guilde coupée ici' });
  assert.notEqual(memberPresence({ ...self, isSelf: false }, { selfMuted: true }).label, 'Guilde coupée ici');
  assert.notEqual(memberPresence(self, { selfMuted: false }).label, 'Guilde coupée ici');
  assert.notEqual(memberPresence(self).label, 'Guilde coupée ici');
  // Another of their devices can still be connected.
  assert.equal(memberPresence({ ...self, connected: true }, { selfMuted: true }).online, true);
});

// One top-level function of admin.js, up to the next one.
function viewFunction(name) {
  const start = adminJs.indexOf(`\nfunction ${name}(`);
  assert.ok(start >= 0, `no function ${name}`);
  const end = adminJs.indexOf('\n}\n', start);
  assert.ok(end > start, `unclosed function ${name}`);
  return adminJs.slice(start, end);
}

test('the dot is drawn only when online, hidden from assistive tech', () => {
  const avatar = viewFunction('presenceAvatar');
  assert.match(avatar, /,\s+online \? h\('span', \{ class: 'presence-dot', 'aria-hidden': 'true' \}\) : null/);
  assert.match(avatar, /avatarNode\(name, avatar\)/);
  assert.match(viewFunction('seenLabel'), /sub seen\$\{online \? ' is-online' : ''\}` \}, label\)/);
});

test('the members list shows the presence of each member', () => {
  const members = viewFunction('renderMembers');
  assert.match(members, /memberPresence\(member, \{ selfMuted \}\)/);
  assert.match(members, /line is-member\$\{presence\.online \? '' : ' is-off'\}/);
  assert.match(members, /presenceAvatar\(member\.displayName, member\.avatar, presence\.online\)/);
  assert.match(members, /seenLabel\(presence\.label, presence\.online\)/);
});

test('the devices list shows the presence of each device', () => {
  const device = viewFunction('renderDevice');
  assert.match(device, /line is-device\$\{online \? '' : ' is-off'\}/);
  assert.match(device, /const online = Boolean\(device\.connected\);/);
  assert.match(device, /presenceAvatar\(device\.memberName \|\| device\.label, null, online\)/);
  assert.match(device, /seenLabel\(devicePresenceLabel\(device\), online\)/);
});

test('online is drawn in green: a dot on the avatar and the label', () => {
  assert.match(ruleBody('.presence-dot'), /background:\s*var\(--green\)/);
  assert.match(ruleBody('.presence-dot'), /position:\s*absolute/);
  assert.match(ruleBody('.presence-avatar'), /position:\s*relative/);
  // Two classes on the label: `.line .sub` sets the grey colour and must lose.
  assert.match(ruleBody('.line .seen.is-online'), /color:\s*var\(--green-text\)/);
  for (const row of ['.line.is-member.is-off .avatar', '.line.is-device.is-off .avatar']) {
    const opacity = Number(/opacity:\s*([\d.]+)/.exec(ruleBody(row))?.[1]);
    assert.ok(opacity > 0 && opacity < 1, `${row} must be dimmed, got opacity ${opacity}`);
  }
});

test('no other text colour of the cell beats the green label', () => {
  const classes = (selector) => selector.split('.').length - 1;
  const rivals = [...`${read('styles/base.css')}\n${css}`.matchAll(/([^{}]+)\{([^{}]*)\}/g)]
    .filter((match) => /(?:^|[;\s])color:/.test(match[2]))
    .flatMap((match) => match[1].replace(/\/\*[\s\S]*?\*\//g, '').split(',').map((part) => part.trim()))
    // Same element: `.sub` and/or `.seen`, with nothing else after it.
    .filter((selector) => /(?:^|\s)(?:\.sub|\.seen)+$/.test(selector));
  assert.ok(rivals.includes('.line .sub'), 'the grey rule was not found: the scan is broken');
  for (const selector of rivals) {
    assert.ok(classes(selector) < classes('.line .seen.is-online'), `${selector} may override the green label`);
  }
});

test('the dot keeps a visible size and the avatar wrapper never shrinks', () => {
  const px = (body, property) => Number(new RegExp(`(?:^|;|\\s)${property}:\\s*(\\d+)px`).exec(body)?.[1]);
  const dot = ruleBody('.presence-dot');
  for (const property of ['width', 'height']) {
    // The border is drawn inside the box: the green part is what is left.
    const green = px(dot, property) - 2 * px(dot, 'border');
    assert.ok(green >= 8, `${property}: only ${green}px of green left`);
    assert.equal(px(ruleBody('.presence-avatar'), property), 30, property);
  }
  assert.match(ruleBody('.presence-avatar'), /flex:\s*none/);
  // Pinned to the bottom right corner: without an offset it falls under it.
  for (const property of ['right', 'bottom']) {
    assert.match(dot, new RegExp(`(?:^|;|\\s)${property}:\\s*-?\\d+px`), property);
  }
  assert.match(dot, /border-radius:\s*50%/);
  // High-contrast mode would otherwise replace the green fill.
  assert.match(dot, /forced-color-adjust:\s*none/);
});
