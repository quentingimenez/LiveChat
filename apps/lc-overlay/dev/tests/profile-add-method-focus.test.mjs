// « Mon profil » → « Ajouter un appareil » : une méthode ouverte reste seule.
//
// Régression : le code créé s'affichait sous sa ligne, au milieu des autres
// méthodes, et pouvait sortir de la zone visible du dialogue. Une méthode qui
// vient de produire son code masque désormais les autres et fait apparaître un
// bouton de retour à la liste ; une création refusée ne change rien. Sans DOM
// dans les dépendances de l'overlay, le test couvre les helpers
// (core/method-focus.js) et le câblage des quatre méthodes dans profile.js.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { openMethod, showAllMethods, showOnlyMethod } from '../../web/app/core/method-focus.js';

const profile = readFileSync(new URL('../../web/app/views/profile.js', import.meta.url), 'utf8');

function fakeNode(hidden = false) {
  return {
    hidden,
    scrolled: 0,
    scrollIntoView() {
      this.scrolled += 1;
    },
  };
}

function fakeList() {
  return { cards: [fakeNode(), fakeNode(), fakeNode(), fakeNode()], back: fakeNode(true) };
}

const hiddenOf = (cards) => cards.map((card) => card.hidden);

test('une méthode ouverte masque les autres et montre le retour', async () => {
  const { cards, back } = fakeList();

  await openMethod(cards, back, cards[2], async () => true);

  assert.deepEqual(hiddenOf(cards), [true, true, false, true]);
  assert.equal(back.hidden, false);
  assert.equal(cards[2].scrolled, 1, 'la méthode ouverte doit être amenée dans la zone visible');
  assert.equal(cards[0].scrolled + cards[1].scrolled + cards[3].scrolled, 0);
});

test('une création refusée laisse la liste entière', async () => {
  const { cards, back } = fakeList();

  await openMethod(cards, back, cards[1], async () => false);
  await openMethod(cards, back, cards[1], async () => undefined);

  assert.deepEqual(hiddenOf(cards), [false, false, false, false]);
  assert.equal(back.hidden, true);
  assert.equal(cards[1].scrolled, 0);
});

test('la méthode n’est isolée qu’une fois son code obtenu', async () => {
  const { cards, back } = fakeList();
  let release;
  const pending = openMethod(cards, back, cards[0], () => new Promise((resolve) => (release = resolve)));

  assert.deepEqual(hiddenOf(cards), [false, false, false, false]);
  release(true);
  await pending;
  assert.deepEqual(hiddenOf(cards), [false, true, true, true]);
});

test('le retour réaffiche toutes les méthodes et se masque', () => {
  const { cards, back } = fakeList();
  showOnlyMethod(cards, back, cards[3]);

  showAllMethods(cards, back);

  assert.deepEqual(hiddenOf(cards), [false, false, false, false]);
  assert.equal(back.hidden, true);
});

test('ouvrir une autre méthode déplace l’isolement', () => {
  const { cards, back } = fakeList();
  showOnlyMethod(cards, back, cards[0]);
  showOnlyMethod(cards, back, cards[1]);

  assert.deepEqual(hiddenOf(cards), [true, false, true, true]);
  assert.equal(back.hidden, false);
});

test('une carte étrangère à la liste ne masque rien', () => {
  const { cards, back } = fakeList();

  showOnlyMethod(cards, back, fakeNode());

  assert.deepEqual(hiddenOf(cards), [false, false, false, false]);
  assert.equal(back.hidden, true);
});

test('une seule méthode (membre sans droit de jouer) s’ouvre sans rien masquer d’autre', () => {
  const cards = [fakeNode()];
  const back = fakeNode(true);

  showOnlyMethod(cards, back, cards[0]);

  assert.deepEqual(hiddenOf(cards), [false]);
  assert.equal(back.hidden, false);
});

test('les quatre méthodes du profil passent par la carte qui isole', () => {
  for (const make of ['makeDeviceCode', 'makeExtensionCode', 'makeIosToken', 'makeAndroidCode']) {
    assert.match(profile, new RegExp(`methodCard\\('[^']+', '[^']+', ${make}, \\w+Panel\\)`), `${make} n’isole pas sa méthode`);
    assert.ok(!profile.includes(`onClick: ${make}`), `${make} est encore branché directement sur son bouton`);
    // openMethod n'isole la méthode que si sa création répond `true`.
    const start = profile.indexOf(`const ${make} = async () => {`);
    assert.ok(start !== -1, `${make} introuvable`);
    const body = profile.slice(start, profile.indexOf('\n    };', start));
    assert.match(body, /\.hidden = false;[\s\S]*return true;/, `${make} n’annonce pas que son code est affiché`);
    assert.ok(!/return;/.test(body), `${make} doit répondre true ou false, jamais rien`);
  }
  assert.ok(profile.includes('openMethod(methodCards, methodsBack, card, make)'));
  assert.ok(profile.includes('showAllMethods(methodCards, methodsBack)'));
});
