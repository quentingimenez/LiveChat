// Soundboard tab — the window of a sound (views/media-detail.js reused by
// views/soundboard.js through its `thumb` and `cardFor` options). What this
// file protects, beyond the settings themselves (soundboard-editing):
//  - the window belongs to the soundboard: leaving the tab closes it, and so
//    does a sound that disappears (its media left the board);
//  - a sound hidden by the search or the favorites filter still opens: the
//    filters are cleared so its pad exists;
//  - the window listens to the sound at its own level and never with a link
//    that has expired;
//  - after a repaint replaced the pad, the window closes on the new pad (a
//    flight) instead of fading away.

import assert from 'node:assert/strict';
import { after, beforeEach, test } from 'node:test';

import { createSoundboardHarness, httpError, soundboardBody } from './helpers/soundboard-harness.mjs';

const harness = await createSoundboardHarness();
after(() => harness.done());
const { shell, emit, viewRoot, open, settle, settleMany, dialogRoot, pad, detailPart, detailWindow } = harness;
await import('../../web/app/views/board.js');

beforeEach(() => harness.reset());

function held() {
  let release;
  const promise = new Promise((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

const LOST_SOUND = { accelerator: 'Ctrl+1', source: 'soundboard_sound', itemId: 's-boom', reason: 'os_refused' };

// Waits for the window's transition to reach `name` (or the window to go).
async function transitionIs(name, limit = 2000) {
  const deadline = Date.now() + limit;
  while (Date.now() < deadline) {
    const page = detailWindow();
    if (!page || page.dataset.transition === name) {
      return page ? page.dataset.transition : null;
    }
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
  return detailWindow() ? detailWindow().dataset.transition : null;
}

test('leaving the tab closes the window of the sound', async () => {
  await open();
  await harness.openDetail('s-boom');
  assert.ok(detailWindow());
  harness.view.closeSoundboardDetail();
  assert.equal(await harness.closed(), true);
  assert.equal(detailWindow(), null);
  // Nothing open: leaving the tab again is harmless.
  harness.view.closeSoundboardDetail();
  assert.equal(detailWindow(), null);
});

test('the window closes when its sound disappears from the soundboard', async () => {
  await open();
  await harness.openDetail('s-boom');
  shell.body = () => {
    const body = soundboardBody();
    body.entries = body.entries.filter((entry) => entry.itemId !== 's-boom');
    return body;
  };
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  assert.equal(await harness.closed(), true, 'its media left the board');
  assert.equal(pad('s-boom'), null);
  assert.ok(pad('s-bruh'), 'the others stay');
});

test('another sound changing leaves the open window alone, and refreshes it', async () => {
  await open();
  await harness.openDetail('s-boom');
  const before = detailPart('.sb-volume');
  shell.body = () => {
    const body = soundboardBody();
    body.entries[0].volume = 35;
    body.entries[1].volume = 10;
    return body;
  };
  emit('overlay://soundboard-changed', { guildId: '111' });
  await new Promise((resolve) => setTimeout(resolve, 350));
  assert.ok(detailWindow(), 'still open');
  assert.equal(detailPart('.hp-page-title').textContent, 'Vine boom');
  assert.equal(detailPart('.sb-volume').value, '35');
  assert.ok(detailPart('.sb-volume') !== before, 'the column was rebuilt from the new state');
});

test('a sound hidden by the search or the favorites opens with the filters cleared', async () => {
  await open();
  const search = viewRoot.querySelector('.sb-search');
  search.value = 'eclat';
  search.dispatch('input');
  await settle();
  assert.equal(pad('s-boom'), null, 'hidden by the search');
  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  viewRoot.querySelector('.sb-lost').click();
  await settle();
  dialogRoot().querySelector('.sb-lost-list').querySelector('button').click();
  await settle();
  assert.equal(viewRoot.querySelector('.sb-search').value, '', 'the search is cleared');
  assert.ok(pad('s-boom'), 'the pad shows');
  assert.equal(detailPart('.hp-page-title').textContent, 'Vine boom');
});

test('the window has no player for an expired link and plays a good one at the sound’s level', async () => {
  const now = Date.now();
  shell.body = () => {
    const body = soundboardBody();
    body.entries[0].item.mediaUrl = 'https://cdn.example/boom.m4a';
    body.entries[0].item.mediaUrlExpiresAt = now + 3_600_000;
    body.entries[0].volume = 50;
    body.entries[1].item.mediaUrl = 'https://cdn.example/bruh.m4a';
    body.entries[1].item.mediaUrlExpiresAt = now - 1000;
    body.entries[2].item.mediaUrl = 'https://cdn.example/door.m4a';
    body.entries[2].item.mediaUrlExpiresAt = now + 3_600_000;
    body.entries[2].volume = 200;
    return body;
  };
  await open();
  await harness.openDetail('s-boom');
  const audio = detailWindow().querySelector('audio');
  assert.ok(audio, 'a player for a good link');
  assert.equal(audio.src, 'https://cdn.example/boom.m4a');
  const half = audio.volume;
  assert.ok(half > 0 && half < 1, 'a sound at 50 % is heard quieter than full volume');
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);

  await harness.openDetail('s-door');
  assert.equal(detailWindow().querySelector('audio').volume, 1, 'the window’s player cannot exceed full volume, whatever the boost');
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);

  await harness.openDetail('s-bruh');
  assert.equal(detailWindow().querySelector('audio'), null, 'an expired link would only fail');
  assert.ok(detailPart('.hp-page-send'), 'the sound can still be played in the mic');
});

test('a sound moved to another category while its window is open closes on its new pad', async () => {
  await open();
  await harness.openDetail('s-boom');
  const old = pad('s-boom');
  detailPart('.sb-category').value = 'c-b';
  detailPart('.sb-category').dispatch('change');
  await settleMany();
  assert.ok(pad('s-boom') !== old, 'the repaint replaced the pad');
  detailPart('.hp-back').click();
  const seen = new Set();
  const deadline = Date.now() + 2000;
  while (detailWindow() && Date.now() < deadline) {
    seen.add(detailWindow().dataset.transition);
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
  assert.equal(detailWindow(), null);
  assert.ok(seen.has('closing'), `the window flew back to the new pad (saw ${[...seen].join(', ')})`);
});

test('the board of a read-only session offers the window without a way to change anything', async () => {
  await open({ sessionMode: 'invite_read_only' });
  await harness.openDetail('s-boom');
  assert.ok(detailWindow());
  assert.equal(detailPart('.sb-reset'), null);
  assert.equal(detailPart('.sb-move'), null);
  assert.equal(detailPart('.hp-fav'), null);
  assert.equal(detailPart('.sb-volume').disabled, true);
  assert.ok(detailPart('.hp-page-send'), 'listening stays possible');
});

// --- Closing --------------------------------------------------------------------------

test('closing the window while it records a shortcut stops the recording', async () => {
  const closers = {
    'the back button': () => detailPart('.hp-back').click(),
    'leaving the tab': () => harness.view.closeSoundboardDetail(),
  };
  for (const [name, close] of Object.entries(closers)) {
    await harness.reset();
    await open();
    await harness.openDetail('s-boom');
    detailPart('.sb-shortcut').click();
    await settle();
    assert.ok(detailPart('.sb-shortcut').classList.contains('is-capturing'), `${name}: recording`);
    close();
    assert.equal(await harness.closed(), true);
    // A key pressed now defines nothing: no control shows the recording.
    window.dispatch('keydown', { key: '3', keyCode: 51, ctrlKey: true, altKey: false, shiftKey: false, metaKey: false });
    await settleMany();
    assert.equal(shell.commands.some((entry) => entry.name === 'soundboard_check_accelerator'), false, `${name}: no shortcut checked`);
    assert.equal(harness.writes().length, 0, `${name}: nothing saved`);
    await harness.openDetail('s-boom');
    assert.equal(detailPart('.sb-shortcut').classList.contains('is-capturing'), false, `${name}: the recording did not outlive the window`);
    assert.equal(detailPart('.sb-shortcut').textContent.includes('Ctrl + 1'), true, `${name}: the shortcut is still there`);
  }
});

test('a video sound gets a video player, an audio one the audio stage', async () => {
  shell.body = () => {
    const body = soundboardBody();
    body.entries[3].item.mediaUrl = 'https://cdn.example/loose.mp4';
    body.entries[3].item.mediaUrlExpiresAt = Date.now() + 3_600_000;
    return body;
  };
  await open();
  await harness.openDetail('s-loose');
  assert.equal(detailWindow().querySelector('video').src, 'https://cdn.example/loose.mp4');
  assert.equal(detailWindow().querySelector('.hp-page-audio'), null, 'no audio stage');
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);
  await harness.openDetail('s-boom');
  assert.ok(detailWindow().querySelector('.hp-page-audio'), 'the audio stage');
  assert.equal(detailWindow().querySelector('video'), null);
});

test('closing a window that records nothing does not repaint the soundboard', async () => {
  await open();
  await harness.openDetail('s-bruh');
  const painted = pad('s-bruh');
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);
  assert.ok(pad('s-bruh') === painted, 'the pads are the same nodes');
});

test('a window that opens while another is closing is not cut short by it', async () => {
  await open();
  await harness.openDetail('s-boom');
  detailPart('.hp-back').click();
  // The second window opens over the first one's closing.
  pad('s-bruh').querySelector('.sb-pad-more').click();
  await settle();
  const pages = document.body.querySelectorAll('.hp-page');
  const second = pages.at(-1);
  assert.equal(second.getAttribute('aria-label'), 'Détails de Bruh');
  second.querySelector('.sb-shortcut').click();
  await settle();
  assert.ok(second.querySelector('.sb-shortcut').classList.contains('is-capturing'), 'the second window records');
  const deadline = Date.now() + 2000;
  while (document.body.querySelectorAll('.hp-page').length > 1 && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.equal(document.body.querySelectorAll('.hp-page').length, 1, 'the first window is gone');
  assert.ok(detailPart('.sb-shortcut').classList.contains('is-capturing'), 'its recording went on');
});

test('the focus goes back to the sound’s settings button, unless it was put somewhere else', async () => {
  await open();
  const goes = async (itemId, focusAfterClick) => {
    await harness.openDetail(itemId);
    detailPart('.hp-back').click();
    document.activeElement = focusAfterClick();
    assert.equal(await harness.closed(), true);
  };
  await goes('s-boom', () => null);
  assert.ok(document.activeElement === pad('s-boom').querySelector('.sb-pad-more'), 'from nothing');
  await goes('s-bruh', () => document.body);
  assert.ok(document.activeElement === pad('s-bruh').querySelector('.sb-pad-more'), 'from the body');
  const search = viewRoot.querySelector('.sb-search');
  await goes('s-door', () => search);
  assert.ok(document.activeElement === search, 'a focus put elsewhere stays');
});

// --- Opening ----------------------------------------------------------------------------

test('opening a window ends the recording of a category’s shortcut', async () => {
  await open();
  harness.shell.answers.set('soundboard_check_accelerator', { ok: true });
  const section = harness.section('c-b');
  section.querySelector('.sb-section-more').dispatch('click', { clientX: 5, clientY: 5 });
  harness.menuItems().find((entry) => entry.label === 'Définir un raccourci aléatoire').node.click();
  await settle();
  assert.ok(harness.section('c-b').querySelector('.sb-shortcut.is-capturing'), 'the category records');
  emit('overlay://shortcut-conflicts', [LOST_SOUND]);
  await settle();
  viewRoot.querySelector('.sb-lost').click();
  await settle();
  dialogRoot().querySelector('.sb-lost-list').querySelector('button').click();
  await settle();
  assert.ok(detailWindow(), 'the window is open');
  assert.equal(harness.section('c-b').querySelector('.sb-shortcut.is-capturing'), null, 'the category stopped recording');
});

test('a sound the favorites filter hides opens with the filter cleared', async () => {
  await open();
  viewRoot.querySelector('.sb-favorites').click();
  await settle();
  assert.equal(pad('s-bruh'), null, 'hidden by the favorites');
  emit('overlay://shortcut-conflicts', [{ ...LOST_SOUND, itemId: 's-bruh' }]);
  await settle();
  viewRoot.querySelector('.sb-lost').click();
  await settle();
  dialogRoot().querySelector('.sb-lost-list').querySelector('button').click();
  await settle();
  assert.ok(pad('s-bruh'), 'the pad shows');
  assert.equal(detailPart('.hp-page-title').textContent, 'Bruh');
  assert.equal(viewRoot.querySelector('.sb-favorites').classList.contains('is-active'), false, 'the chip is off');
});

// --- What the window is built from ------------------------------------------------------

test('the window grows from the shape of the sound’s picture', async () => {
  shell.body = () => {
    const body = soundboardBody();
    body.entries[0].item.artwork = { url: 'https://cdn.example/boom.jpg', width: 300, height: 200 };
    body.entries[1].item.artwork = { url: 'https://cdn.example/bruh.jpg', width: 300, height: 0 };
    return body;
  };
  await open();
  await harness.openDetail('s-boom');
  assert.equal(detailWindow()._ratio, 1.5, 'the picture’s own ratio');
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);
  await harness.openDetail('s-bruh');
  assert.equal(detailWindow()._ratio, 2, 'an unknown size falls back on the audio shape');
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);
  await harness.openDetail('s-door');
  assert.equal(detailWindow()._ratio, 2, 'no picture, the audio shape');
});

test('a link without an expiry is still played', async () => {
  shell.body = () => {
    const body = soundboardBody();
    body.entries[0].item.mediaUrl = 'https://cdn.example/boom.m4a';
    body.entries[0].item.mediaUrlExpiresAt = null;
    return body;
  };
  await open();
  await harness.openDetail('s-boom');
  assert.equal(detailWindow().querySelector('audio').src, 'https://cdn.example/boom.m4a');
});

test('the window is built from the board’s parts, and its buttons submit nothing', async () => {
  await open();
  await harness.openDetail('s-boom');
  const window = detailWindow();
  // The kicker and the title, with their full text on hover.
  const head = window.querySelector('.hp-page-head');
  assert.equal(head.querySelector('.hp-page-kicker').getAttribute('title'), 'Audio · 0:03');
  assert.equal(head.querySelector('.hp-page-title').getAttribute('title'), 'Vine boom');
  // The play button sits in the actions of the action zone, the place and reset buttons beside it.
  const zone = window.querySelector('.hp-page-actionzone');
  assert.ok(zone.querySelector('.hp-page-actions').querySelector('.hp-page-send'), 'play in the actions');
  assert.ok(zone.querySelector('.hp-page-secondary').querySelector('.sb-reset'), 'the reset to the default section in the secondary actions');
  assert.ok(zone.querySelector('.hp-page-secondary').querySelector('.sb-move'), 'the place buttons too');
  // The favorite toggle: a star and its words, named by its state.
  const favorite = detailPart('.hp-fav');
  assert.equal(favorite.getAttribute('title'), 'Retirer des favoris');
  assert.equal(favorite.querySelector('.hp-fav-glyph').querySelectorAll('svg').length, 1);
  assert.equal(favorite.querySelector('.hp-fav-label').textContent, 'Retirer des favoris');
  const buttons = [favorite, detailPart('.hp-page-send'), detailPart('.sb-reset'), ...detailPart('.sb-move').querySelectorAll('button')];
  assert.equal(buttons.length, 5);
  assert.deepEqual(buttons.map((node) => node.getAttribute('type')), ['button', 'button', 'button', 'button', 'button']);
  detailPart('.hp-back').click();
  assert.equal(await harness.closed(), true);
  await harness.openDetail('s-bruh');
  assert.equal(detailPart('.hp-fav').getAttribute('title'), 'Ajouter aux favoris');
  assert.equal(detailPart('.hp-fav').querySelector('.hp-fav-label').textContent, 'Ajouter aux favoris');
});
