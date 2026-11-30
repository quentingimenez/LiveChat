// Carte « en cours » compacte de la file (node:test).
//
// Ce que ce fichier protège : la file garde un aperçu éditorial du média en
// cours — tuile de type, titre sur une ligne, origine/auteur et badge « En
// cours » — mais ne duplique plus l'horloge ni la barre de progression de la
// barre à l'antenne. Le transport reste dans le footer.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const queue = read('views/queue.js');
const css = read('styles/queue.css');

function nowCard() {
  const start = queue.indexOf("class: 'now now-compact'");
  assert.notEqual(start, -1, 'la carte en cours compacte existe');
  const end = queue.indexOf('now-live', start);
  assert.notEqual(end, -1, 'la carte en cours porte le badge « En cours »');
  return queue.slice(start, end + 40);
}

test('la carte en cours reste un aperçu, sans horloge ni progression', () => {
  const card = nowCard();
  assert.match(card, /class: 'now-art'/);
  assert.match(card, /icon\(nowIcon\(playing\)\)/);
  assert.match(card, /class: 'now-copy'/);
  assert.match(card, /class: 'now-title'/);
  assert.match(card, /class: 'row now-meta'/);
  assert.match(card, /class: 'badge now-live'/);
  assert.match(card, /'En cours'/);
  assert.doesNotMatch(card, /data-queue-clock/);
  assert.doesNotMatch(card, /data-queue-progress/);
  assert.doesNotMatch(card, /class: 'progress'/);
  assert.doesNotMatch(queue, /queueProgressStyle/);
});

test('la tuile reprend le type du média, avec un repli neutre', () => {
  const helper = queue.match(/function nowIcon\(job\) \{[\s\S]*?\r?\n\}/);
  assert.ok(helper, 'le helper nowIcon existe');
  assert.match(helper[0], /job\.media\?\.kind \|\| job\.kind/);
  assert.match(helper[0], /kind === 'video'/);
  assert.match(helper[0], /kind === 'image'/);
  assert.match(helper[0], /kind === 'audio'/);
  assert.match(helper[0], /\? kind : 'play'/);
});

test('le titre tient sur une ligne et ne pousse pas la rangée méta', () => {
  const rule = css.match(/\.now-title \{[\s\S]*?\r?\n\}/);
  assert.ok(rule, 'la règle .now-title existe');
  assert.match(rule[0], /display: block;/);
  assert.match(rule[0], /overflow: hidden;/);
  assert.match(rule[0], /text-overflow: ellipsis;/);
  assert.match(rule[0], /white-space: nowrap;/);

  const card = nowCard();
  assert.ok(
    card.indexOf("class: 'now-title'") < card.indexOf("class: 'row now-meta'"),
    'le titre précède la rangée origine/auteur',
  );
});

test("l'origine et l'auteur tiennent sur une ligne, l'auteur s'abrège", () => {
  const card = nowCard();
  const meta = card.match(/class: 'row now-meta'[\s\S]*?now-live/);
  assert.ok(meta, 'la rangée now-meta existe');
  assert.match(meta[0], /originBadge\(playing\)/);
  assert.match(meta[0], /par \$\{playing\.authorName\}/);
  assert.doesNotMatch(meta[0], /now-title/, 'le titre reste hors de la rangée méta');
  assert.doesNotMatch(meta[0], /data-queue-clock/);

  const metaRule = css.match(/\.now-meta \{[\s\S]*?\r?\n\}/);
  assert.ok(metaRule, 'la règle .now-meta existe');
  assert.match(metaRule[0], /flex-wrap: nowrap;/);
  assert.match(metaRule[0], /min-width: 0;/);

  const author = css.match(/\.now-author \{[\s\S]*?\r?\n\}/);
  assert.ok(author, 'la règle .now-author existe');
  assert.match(author[0], /text-overflow: ellipsis;/);
  assert.match(author[0], /white-space: nowrap;/);
});

test('la carte est une rangée flexible avec une tuile et un badge fixes', () => {
  const cardRule = css.match(/\.now \{[\s\S]*?\r?\n\}/);
  assert.ok(cardRule, 'la règle .now existe');
  assert.match(cardRule[0], /display: flex;/);
  assert.match(cardRule[0], /align-items: center;/);
  assert.match(cardRule[0], /gap: 12px;/);

  const art = css.match(/\.now-art \{[\s\S]*?\r?\n\}/);
  assert.ok(art, 'la règle .now-art existe');
  assert.match(art[0], /flex: none;/);
  assert.match(art[0], /width: 40px;/);
  assert.match(art[0], /height: 40px;/);

  const live = css.match(/\.now-live \{[\s\S]*?\r?\n\}/);
  assert.ok(live, 'la règle .now-live existe');
  assert.match(live[0], /flex: none;/);
});
