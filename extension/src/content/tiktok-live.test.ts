// Ce que ce fichier protège : une carte du fil n'est un LIVE que si son lecteur
// est enveloppé, dans la carte, par un lien `/@compte/live`. Un lien de LIVE
// ailleurs (avatar d'un auteur en direct, lien autour de la carte) ne suffit pas.
import { Window } from 'happy-dom';
import { describe, expect, it } from 'vitest';
import { findLiveUrlInCard, findTikTokCard } from './tiktok-live';

const BASE = 'https://www.tiktok.com/';

const mount = (html: string): Document => {
  const win = new Window({ url: BASE });
  win.document.body.innerHTML = html;
  return win.document as unknown as Document;
};

const cardOf = (html: string): Element => mount(html).querySelector('article')!;

describe('findLiveUrlInCard', () => {
  it('rend le LIVE dont le lien enveloppe le lecteur', () => {
    const card = cardOf('<article><a href="/@Some.User/live?enter_method=live_cell"><div><video></video></div></a></article>');

    expect(findLiveUrlInCard(card, BASE)).toBe('https://www.tiktok.com/@some.user/live');
  });

  it('ignore un lien de LIVE qui n’enveloppe pas le lecteur', () => {
    const card = cardOf('<article><video></video><a href="/@author/live">LIVE</a></article>');

    expect(findLiveUrlInCard(card, BASE)).toBeNull();
  });

  it('ignore un lien de LIVE placé autour de la carte', () => {
    const card = cardOf('<a href="/@outer/live"><article><video></video></article></a>');

    expect(findLiveUrlInCard(card, BASE)).toBeNull();
  });

  it('passe un lecteur enveloppé par un autre lien et trouve le LIVE suivant', () => {
    const card = cardOf(
      '<article><a href="/@user/video/7591173294007651598"><video></video></a><a href="/@user/live"><video></video></a></article>',
    );

    expect(findLiveUrlInCard(card, BASE)).toBe('https://www.tiktok.com/@user/live');
  });

  it('ne rend rien pour une carte sans lecteur', () => {
    expect(findLiveUrlInCard(cardOf('<article><a href="/@user/live"></a></article>'), BASE)).toBeNull();
  });
});

describe('findTikTokCard', () => {
  it('remonte à la carte du fil, article ou conteneur marqué', () => {
    const doc = mount(
      '<article id="a"><section><span id="in-article"></span></section></article>' +
        '<div id="b" data-e2e="recommend-list-item-container"><span id="in-div"></span></div>' +
        '<main><span id="outside"></span></main>',
    );

    expect(findTikTokCard(doc.querySelector('#in-article')!)?.id).toBe('a');
    expect(findTikTokCard(doc.querySelector('#in-div')!)?.id).toBe('b');
    expect(findTikTokCard(doc.querySelector('#outside')!)).toBeNull();
  });
});
