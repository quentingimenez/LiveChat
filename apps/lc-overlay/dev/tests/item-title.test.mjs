// The name the board gives a media (core/item-title.js), shared by the board
// cards and the soundboard.
//
// What this file protects:
//  - a title always wins over the link;
//  - an untitled media is named after the host of its source link, without
//    a leading `www.` (and only a leading one);
//  - an untitled media without a usable link (none, empty, not a URL, or a
//    URL without host) is « Sans titre », never an empty name.

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { itemTitle } from '../../web/app/core/item-title.js';

test('a title wins over the link', () => {
  assert.equal(itemTitle({ title: 'Vine boom', media: { sourceUrl: 'https://www.tiktok.com/@x/video/1' } }), 'Vine boom');
});

test('an untitled media is named after the host of its link, without www.', () => {
  assert.equal(itemTitle({ title: '', media: { sourceUrl: 'https://www.tiktok.com/@x/video/1' } }), 'tiktok.com');
  assert.equal(itemTitle({ title: null, media: { sourceUrl: 'https://youtube.com/watch?v=1' } }), 'youtube.com');
  // Only a leading `www.` goes.
  assert.equal(itemTitle({ media: { sourceUrl: 'https://cdn.www.example.com/a.mp3' } }), 'cdn.www.example.com');
  assert.equal(itemTitle({ media: { sourceUrl: 'https://wwwx.example.com/a.mp3' } }), 'wwwx.example.com');
});

test('an untitled media without a usable link is « Sans titre »', () => {
  for (const media of [{}, { sourceUrl: '' }, { sourceUrl: 'pas un lien' }, { sourceUrl: 'file:///C:/sons/boom.mp3' }, null]) {
    assert.equal(itemTitle({ title: '', media }), 'Sans titre', JSON.stringify(media));
  }
});
