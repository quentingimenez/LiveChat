// Ce que ce fichier protège : sur le fil « Pour toi », une carte de LIVE n'a ni
// identifiant de vidéo ni lien `/video/` ; son seul lien est `/@compte/live`.
// Le bouton LiveChat doit envoyer ce LIVE, et jamais le TikTok regardé juste
// avant, que le service worker garde en mémoire comme dernière capture.
// Les cartes reprennent le DOM relevé sur tiktok.com en décembre 2026.
import { afterEach, describe, expect, it } from 'vitest';
import { loadSite, trusted, type SiteFixture } from './testSupport';

const fixtures: SiteFixture[] = [];

afterEach(() => {
  while (fixtures.length) {
    fixtures.pop()!.dispose();
  }
});

const BUTTON_SELECTOR = '#lce-tiktok-inline-button';
const FEED_URL = 'https://www.tiktok.com/';
const PREVIOUS_VIDEO_URL = 'https://www.tiktok.com/@previous/video/7700000000000000001';
const LIVE_QUERY = 'enter_from_merge=homepage_hot&amp;enter_method=live_cell&amp;session_position=1';

const LIVE_CARD = [
  '<article data-e2e="recommend-list-item-container">',
  '<section data-e2e="feed-video">',
  '<button data-e2e="more-menu-icon" data-more-menu-item-id="live_7715811610967345942"></button>',
  `<a href="/@DeadUnstable/live?${LIVE_QUERY}" target="tiktok_live_view_window">`,
  '<div><video src="blob:https://www.tiktok.com/e6decf3c-2ec0-4a0f-b697-3eabab4a9341"></video></div>',
  '</a>',
  '</section>',
  '<section class="action-col">',
  `<a data-e2e="video-author-avatar" href="/@DeadUnstable/live?${LIVE_QUERY}"></a>`,
  '<button><span data-e2e="live-like-icon"></span></button>',
  '<button><span data-e2e="live-share-icon"></span></button>',
  '</section>',
  '</article>',
].join('');

// Vidéo ordinaire dont l'auteur est en direct : son avatar pointe vers son LIVE,
// mais la carte reste une vidéo.
const VIDEO_CARD_OF_LIVE_AUTHOR = [
  '<article data-e2e="recommend-list-item-container">',
  '<section data-e2e="feed-video">',
  '<div id="xgwrapper-0-7715479861099367713">',
  '<video src="blob:https://www.tiktok.com/c7af0669-9f3f-4988-a914-069dd6905a15"></video>',
  '</div>',
  '</section>',
  '<section class="action-col">',
  '<a data-e2e="video-author-avatar" href="/@author/live"></a>',
  '<button><span data-e2e="like-icon"></span></button>',
  '<button><span data-e2e="comment-icon"></span></button>',
  '<button><span data-e2e="share-icon"></span></button>',
  '</section>',
  '</article>',
].join('');

interface RuntimeMessage {
  type: string;
  url?: string;
  source?: string;
}

/** Le service worker se souvient du TikTok précédent, comme après un défilement. */
const rememberPreviousVideo = (fixture: SiteFixture): void => {
  fixture.runtimeSend.mockImplementation(async (message: RuntimeMessage) => {
    if (message.type === 'lce/get-auth-state') {
      return { ok: true, hasSettings: true };
    }
    if (message.type === 'lce/tiktok-get-captured-url') {
      return { ok: true, url: PREVIOUS_VIDEO_URL };
    }
    return { ok: true, message: 'ok' };
  });
};

const sentUrls = (fixture: SiteFixture): Array<string | undefined> =>
  fixture.runtimeSend.mock.calls
    .map(([message]) => message as RuntimeMessage)
    .filter((message) => message.type === 'lce/send-quick')
    .map((message) => message.url);

const clickAndWaitForSend = async (fixture: SiteFixture): Promise<void> => {
  const button = fixture.doc.querySelector<HTMLButtonElement>(BUTTON_SELECTOR);
  expect(button, 'le bouton LiveChat n’est pas injecté dans la carte').not.toBeNull();
  button!.dispatchEvent(trusted(new fixture.win.MouseEvent('click', { bubbles: true, cancelable: true })));
  // Le clic simple attend 260 ms un éventuel double-clic avant d'envoyer.
  await new Promise<void>((resolve) => {
    setTimeout(resolve, 450);
  });
};

const askActiveMediaUrl = async (fixture: SiteFixture): Promise<unknown> =>
  new Promise((resolve) => {
    for (const [listener] of fixture.onMessage.mock.calls) {
      (listener as (message: unknown, sender: unknown, respond: (value: unknown) => void) => unknown)(
        { type: 'lce/get-active-media-url' },
        {},
        resolve,
      );
    }
  });

describe('bouton TikTok sur une carte de LIVE du fil', () => {
  it('envoie le LIVE affiché, pas le TikTok précédent gardé par le service worker', async () => {
    const fixture = await loadSite('tiktok', { url: FEED_URL, html: LIVE_CARD });
    fixtures.push(fixture);
    rememberPreviousVideo(fixture);

    await clickAndWaitForSend(fixture);

    expect(sentUrls(fixture)).toEqual(['https://www.tiktok.com/@deadunstable/live']);
  });

  it('envoie toujours la vidéo quand seul l’avatar de l’auteur pointe vers son LIVE', async () => {
    const fixture = await loadSite('tiktok', { url: FEED_URL, html: VIDEO_CARD_OF_LIVE_AUTHOR });
    fixtures.push(fixture);
    rememberPreviousVideo(fixture);

    await clickAndWaitForSend(fixture);

    expect(sentUrls(fixture)).toEqual(['https://www.tiktok.com/video/7715479861099367713']);
  });

  it('suit la carte qui porte le bouton quand une autre vidéo est aussi à l’écran', async () => {
    // La vidéo ordinaire, sans colonne d'actions, précède le LIVE dans le DOM :
    // à géométrie égale, c'est elle la « vidéo la plus visible ».
    const videoWithoutActions = VIDEO_CARD_OF_LIVE_AUTHOR.replace(/<section class="action-col">.*<\/section>/, '');
    const fixture = await loadSite('tiktok', { url: FEED_URL, html: videoWithoutActions + LIVE_CARD });
    fixtures.push(fixture);
    rememberPreviousVideo(fixture);

    await clickAndWaitForSend(fixture);

    expect(sentUrls(fixture)).toEqual(['https://www.tiktok.com/@deadunstable/live']);
  });

  it('donne le LIVE à la popup quand la carte n’a pas encore de colonne d’actions', async () => {
    const liveWithoutActions = LIVE_CARD.replace(/<section class="action-col">.*<\/section>/, '');
    const fixture = await loadSite('tiktok', { url: FEED_URL, html: liveWithoutActions });
    fixtures.push(fixture);
    rememberPreviousVideo(fixture);

    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBeNull();
    expect(await askActiveMediaUrl(fixture)).toEqual({
      ok: true,
      url: 'https://www.tiktok.com/@deadunstable/live',
    });
  });

  it('donne le LIVE à la popup quand l’onglet est sur la page du LIVE', async () => {
    const fixture = await loadSite('tiktok', {
      url: 'https://www.tiktok.com/@DeadUnstable/live?enter_method=live_cell',
      html: '<main><video src="blob:https://www.tiktok.com/e6decf3c"></video></main>',
    });
    fixtures.push(fixture);
    rememberPreviousVideo(fixture);

    expect(await askActiveMediaUrl(fixture)).toEqual({
      ok: true,
      url: 'https://www.tiktok.com/@deadunstable/live',
    });
  });
});
