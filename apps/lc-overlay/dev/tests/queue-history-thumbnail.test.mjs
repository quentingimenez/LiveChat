// Miniature d'une ligne de l'historique de la file (node:test).
//
// Ce que ce fichier protège : chaque ligne de l'historique montre l'image du
// média joué (la cover d'une vidéo ou d'un son, l'image elle-même) pour que
// deux lectures se distinguent d'un coup d'œil ; sans image — texte direct,
// média purgé, cover jamais produite, serveur plus ancien — la tuile garde le
// glyphe du type de média au lieu d'un cadre vide, et une image qui ne charge
// pas retombe sur ce même glyphe.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { historyTile } from '../../web/app/core/history-thumbnail.js';

const read = (path) => readFileSync(new URL(`../../web/app/${path}`, import.meta.url), 'utf8');
const queue = read('views/queue.js');
const css = read('styles/queue.css');

const URL_ = 'https://api.example.test/overlay/media-board/media/c1?clientId=k&exp=1&sig=ab';
const video = { kind: 'video', media: { kind: 'video' }, thumbnail: { url: URL_, width: 480, height: 270, version: 37 } };

test('une ligne avec miniature montre cette image, marquée de sa version', () => {
  const tile = historyTile(video);
  // La cover garde son URL quand elle est réécrite : sans le marqueur, le
  // navigateur resservirait l'ancienne image.
  assert.equal(tile.url, `${URL_}&v=37`);
  assert.equal(tile.icon, 'video');
});

test('sans version, l’URL signée est utilisée telle quelle', () => {
  const tile = historyTile({ ...video, thumbnail: { url: URL_ } });
  assert.equal(tile.url, URL_);
});

test('sans miniature, la tuile garde le glyphe du type de média', () => {
  for (const kind of ['video', 'image', 'audio']) {
    const tile = historyTile({ kind, media: { kind }, thumbnail: null });
    assert.equal(tile.url, null);
    assert.equal(tile.icon, kind);
  }
  // Le type vient du média quand le job ne le porte pas, et inversement.
  assert.equal(historyTile({ media: { kind: 'audio' } }).icon, 'audio');
  assert.equal(historyTile({ kind: 'image', media: null }).icon, 'image');
});

test('un texte direct, un média purgé ou un type inconnu ont un glyphe neutre', () => {
  for (const job of [{ kind: null, media: null, thumbnail: null }, { kind: 'live', media: { kind: 'live' } }, {}, null, undefined]) {
    const tile = historyTile(job);
    assert.equal(tile.url, null);
    assert.equal(tile.icon, 'play');
  }
});

test('une miniature sans URL exploitable est ignorée', () => {
  for (const thumbnail of [{}, { url: '' }, { url: 42 }, 'https://x.test/a.jpg', { url: null, version: 3 }]) {
    const tile = historyTile({ kind: 'video', thumbnail });
    assert.equal(tile.url, null, JSON.stringify(thumbnail));
    assert.equal(tile.icon, 'video');
  }
});

function historyRow() {
  const start = queue.indexOf("class: 'line is-history'");
  assert.notEqual(start, -1, 'la ligne d’historique existe');
  const end = queue.indexOf('relativeTime(job.finishedAt)', start);
  assert.notEqual(end, -1);
  return queue.slice(start, end);
}

test('la ligne d’historique place la tuile entre le statut et le titre', () => {
  const row = historyRow();
  const status = row.indexOf('history-status');
  const thumb = row.indexOf('historyThumb(job)');
  const what = row.indexOf('jobWhat(job, null)');
  assert.ok(status !== -1 && thumb !== -1 && what !== -1, row);
  assert.ok(status < thumb && thumb < what, 'statut, miniature, puis titre');
});

test('la tuile est décorative, chargée à la demande, et retombe sur le glyphe', () => {
  const helper = queue.match(/function historyThumb\(job\) \{[\s\S]*?\r?\n\}/);
  assert.ok(helper, 'le helper historyThumb existe');
  assert.match(helper[0], /historyTile\(job\)/);
  assert.match(helper[0], /'aria-hidden': 'true'/);
  assert.match(helper[0], /loading: 'lazy'/);
  assert.match(helper[0], /alt: ''/);
  // Le glyphe est toujours dans la tuile : il reste visible tant que l'image
  // n'est pas chargée, et revient si elle échoue (URL expirée, fichier perdu).
  assert.match(helper[0], /icon\(tile\.icon\)/);
  assert.match(helper[0], /onLoad:[^\n]*classList\.add\('has-picture'\)/);
  assert.match(helper[0], /onError:[^\n]*\.remove\(\)/);
});

test('la grille de l’historique réserve une colonne à la tuile', () => {
  const grid = css.match(/\.line\.is-history \{[\s\S]*?\r?\n\}/);
  assert.ok(grid, 'la règle .line.is-history existe');
  // Statut, tuile, titre, auteur, date, action : six colonnes pour six cellules.
  const columns = grid[0].match(/grid-template-columns: ([^;]+);/)[1];
  assert.equal(columns, '24px 44px minmax(0, 1fr) 160px 110px 28px');

  const thumb = css.match(/\.history-thumb \{[\s\S]*?\r?\n\}/);
  assert.ok(thumb, 'la règle .history-thumb existe');
  assert.match(thumb[0], /width: 44px;/);
  assert.match(thumb[0], /height: 44px;/);
  assert.match(thumb[0], /overflow: hidden;/);

  const picture = css.match(/\.history-thumb img \{[\s\S]*?\r?\n\}/);
  assert.ok(picture, 'la règle .history-thumb img existe');
  // Portrait TikTok ou paysage YouTube : l'image remplit la tuile sans se déformer.
  assert.match(picture[0], /object-fit: cover;/);
  // Invisible tant qu'elle n'est pas chargée : jamais d'icône d'image cassée.
  assert.match(picture[0], /opacity: 0;/);
  assert.match(css, /\.history-thumb\.has-picture img \{\s*opacity: 1;/);
  assert.match(css, /\.history-thumb\.has-picture \.icon \{\s*visibility: hidden;/);
});
