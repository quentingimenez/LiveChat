// Ce que ce fichier protège : sur la page d'une chaîne Twitch, le bouton
// LiveChat se range avant le bouton Partager, sous le lecteur, et envoie la
// chaîne affichée au moment du clic (Twitch change de chaîne sans recharger la
// page). Aucune autre page du site ne reçoit de bouton.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { clickAndWaitForSend, sentQuick, waitForRescan, watchChildChanges } from './liveTestSupport';
import { loadSite, pointer, trusted, type SiteFixture } from './testSupport';

const fixtures: SiteFixture[] = [];

afterEach(() => {
  vi.restoreAllMocks();
  while (fixtures.length) {
    fixtures.pop()!.dispose();
  }
});

/** Avance l'horloge lue par le script sans figer les minuteries du scanner. */
const shiftClock = (): { advance: (ms: number) => void } => {
  const realNow = Date.now.bind(Date);
  let offset = 0;
  vi.spyOn(Date, 'now').mockImplementation(() => realNow() + offset);

  return {
    advance: (ms) => {
      offset += ms;
    },
  };
};

const BUTTON_SELECTOR = 'button[data-lce-twitch-button]';
const SLOT_SELECTOR = '[data-lce-twitch-slot]';

const load = async (url?: string): Promise<SiteFixture> => {
  const fixture = await loadSite('twitch', url ? { url } : {});
  fixtures.push(fixture);
  return fixture;
};

const mutate = (fixture: SiteFixture): void => {
  fixture.doc.body.appendChild(fixture.doc.createElement('div'));
};

describe('bouton Twitch', () => {
  it('se range juste avant le bouton Partager et envoie la chaîne', async () => {
    const fixture = await load('https://www.twitch.tv/Idreau_?referrer=raid');
    const slot = fixture.doc.querySelector(SLOT_SELECTOR);

    expect(slot?.nextElementSibling?.getAttribute('data-a-target')).toBe('share-button');
    expect(fixture.doc.querySelectorAll(BUTTON_SELECTOR)).toHaveLength(1);

    await clickAndWaitForSend(fixture, BUTTON_SELECTOR);

    expect(sentQuick(fixture)).toEqual([{ url: 'https://www.twitch.tv/idreau_', source: 'twitch' }]);
  });

  it('envoie la chaîne affichée au clic après un changement de chaîne sans rechargement', async () => {
    const fixture = await load('https://www.twitch.tv/first_channel');
    fixture.win.happyDOM.setURL('https://www.twitch.tv/second_channel');

    await clickAndWaitForSend(fixture, BUTTON_SELECTOR);

    expect(sentQuick(fixture)).toEqual([{ url: 'https://www.twitch.tv/second_channel', source: 'twitch' }]);
  });

  it.each(['https://www.twitch.tv/directory', 'https://www.twitch.tv/somechannel/videos', 'https://www.twitch.tv/'])(
    'ne pose aucun bouton sur %s',
    async (url) => {
      const fixture = await load(url);

      expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBeNull();
    },
  );

  it('retire le bouton en quittant la chaîne et ne le double pas en y revenant', async () => {
    const fixture = await load('https://www.twitch.tv/somechannel');

    fixture.win.happyDOM.setURL('https://www.twitch.tv/directory');
    mutate(fixture);
    await waitForRescan(fixture);
    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();

    fixture.win.happyDOM.setURL('https://www.twitch.tv/somechannel');
    mutate(fixture);
    await waitForRescan(fixture);
    expect(fixture.doc.querySelectorAll(SLOT_SELECTOR)).toHaveLength(1);
    expect(fixture.doc.querySelectorAll(BUTTON_SELECTOR)).toHaveLength(1);
  });

  it('replace le bouton quand Twitch reconstruit la rangée d’icônes', async () => {
    const fixture = await load('https://www.twitch.tv/somechannel');
    const row = fixture.doc.querySelector('.channel-actions')!;
    const rebuilt = fixture.doc.createElement('div');
    rebuilt.innerHTML = '<button data-a-target="share-button"></button>';

    row.replaceWith(rebuilt);
    await waitForRescan(fixture);

    expect(rebuilt.querySelector(SLOT_SELECTOR)?.nextElementSibling?.getAttribute('data-a-target')).toBe('share-button');
    expect(fixture.doc.querySelectorAll(SLOT_SELECTOR)).toHaveLength(1);
  });
});

type Reply = { ok?: unknown; message?: unknown } | Error;

/** Le service worker répond `reply` aux envois ; l'autorisation reste acquise. */
const answerSends = (fixture: SiteFixture, reply: () => Promise<Reply> | Reply): void => {
  fixture.runtimeSend.mockImplementation(async (message: { type: string }) => {
    if (message.type === 'lce/get-auth-state') {
      return { ok: true, hasSettings: true };
    }

    const value = await reply();
    if (value instanceof Error) {
      throw value;
    }
    return value;
  });
};

const buttonOf = (fixture: SiteFixture): HTMLButtonElement =>
  fixture.doc.querySelector<HTMLButtonElement>(BUTTON_SELECTOR)!;

const mouse = (fixture: SiteFixture, type: string, detail = 1): Event =>
  trusted(new fixture.win.MouseEvent(type, { bubbles: true, cancelable: true, detail }));

const toastOf = (fixture: SiteFixture): Element | null =>
  fixture.doc.querySelector('#lce-toast-container .lce-toast');

const composedOf = (fixture: SiteFixture): Array<Record<string, unknown>> =>
  fixture.runtimeSend.mock.calls
    .map(([message]) => message as Record<string, unknown>)
    .filter((message) => message.type === 'lce/send-compose');

const authChecks = (fixture: SiteFixture): number =>
  fixture.runtimeSend.mock.calls.filter(([message]) => (message as { type: string }).type === 'lce/get-auth-state')
    .length;

const popoverOf = (fixture: SiteFixture): HTMLElement | null => fixture.doc.querySelector('.lce-compose-popover');

/** Maintien de 600 ms sur le bouton : ouvre la bulle de composition. */
const longPress = async (fixture: SiteFixture, button: HTMLButtonElement): Promise<void> => {
  button.dispatchEvent(pointer(fixture.win, 'pointerdown', { x: 100, y: 100 }));
  await vi.advanceTimersByTimeAsync(600);
  button.dispatchEvent(pointer(fixture.win, 'pointerup', { x: 100, y: 100 }));
};

const submitPopover = async (fixture: SiteFixture, text: string): Promise<void> => {
  const bubble = popoverOf(fixture)!;
  bubble.querySelector('textarea')!.value = text;
  bubble.querySelector('.lce-compose-popover-button-submit')!.dispatchEvent(mouse(fixture, 'click'));
  await vi.advanceTimersByTimeAsync(20);
};

/** Appelle les écouteurs `runtime.onMessage` du script, comme le service worker. */
const receive = (fixture: SiteFixture, message: unknown): void => {
  for (const [listener] of fixture.onMessage.mock.calls) {
    (listener as (message: unknown) => unknown)(message);
  }
};

describe('bouton Twitch — états et erreurs', () => {
  it('n’apparaît pas tant que l’extension n’est pas configurée', async () => {
    const fixture = await loadSite('twitch', { hasSettings: false });
    fixtures.push(fixture);

    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBeNull();
    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });

  it('montre le succès puis revient au repos', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    answerSends(fixture, () => ({ ok: true, message: 'Envoyé au salon' }));

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);

    expect(button.classList.contains('is-success')).toBe(true);
    expect(button.title).toBe('Envoyé au salon');
    expect(toastOf(fixture), 'un succès ne produit pas de toast d’erreur').toBeNull();

    await vi.advanceTimersByTimeAsync(2300);
    expect(button.className).toBe('lce-button-twitch');
    expect(button.title).toBe('Envoyer ce direct Twitch vers LiveChat');
  });

  it.each([
    ['le refus du serveur', { ok: false, message: 'Aucun direct en cours' }, 'Aucun direct en cours'],
    ['une réponse sans message', { ok: true }, 'Réponse invalide du service worker.'],
    ['une réponse vide', null as unknown as Reply, 'Réponse invalide du service worker.'],
    ['un résultat qui n’est pas un booléen', { ok: 'oui', message: 'x' }, 'Réponse invalide du service worker.'],
    ['une panne du service worker', new Error('Extension context invalidated'), 'Extension context invalidated'],
  ])('montre %s sur le bouton et dans un toast', async (_case, reply, shown) => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    answerSends(fixture, () => reply);

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);

    expect(button.classList.contains('is-error')).toBe(true);
    expect(button.classList.contains('is-loading')).toBe(false);
    expect(button.title).toBe(shown);
    expect(toastOf(fixture)?.textContent).toBe(shown);
    expect(toastOf(fixture)?.className).toContain('lce-toast-error');

    await vi.advanceTimersByTimeAsync(2300);
    expect(button.className, 'l’erreur s’efface du bouton').toBe('lce-button-twitch');
  });

  it('montre un message générique quand la panne n’est pas une erreur', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    answerSends(fixture, () => Promise.reject('boom') as Promise<Reply>);

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);

    expect(button.title).toBe('Erreur de communication avec le service worker.');
    expect(button.classList.contains('is-error')).toBe(true);
  });

  it('dit que la chaîne est introuvable quand la page n’en affiche plus, sans rien envoyer', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    // Le bouton est gardé : le rescan qui suit le changement de page le retire.
    const button = buttonOf(fixture);
    fixture.win.happyDOM.setURL('https://www.twitch.tv/directory');

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);

    expect(sentQuick(fixture)).toEqual([]);
    expect(button.title).toBe('Impossible de détecter la chaîne Twitch affichée.');
    expect(button.classList.contains('is-error')).toBe(true);
  });

  it('affiche le chargement, ignore les clics pendant l’envoi, puis se réarme', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    let release: (reply: Reply) => void = () => undefined;
    answerSends(fixture, () => new Promise<Reply>((resolve) => { release = resolve; }));

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);
    expect(button.disabled).toBe(true);
    expect(button.classList.contains('is-loading')).toBe(true);
    expect(button.title).toBe('Envoi en cours...');

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);
    expect(sentQuick(fixture)).toHaveLength(1);

    release({ ok: true, message: 'ok' });
    await vi.advanceTimersByTimeAsync(250);
    expect(button.disabled, 'réarmé avant les 300 ms').toBe(true);
    await vi.advanceTimersByTimeAsync(100);
    expect(button.disabled).toBe(false);

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);
    expect(sentQuick(fixture)).toHaveLength(2);
  });

  it('n’envoie pas au deuxième clic d’un double-clic et ouvre la fenêtre de composition', async () => {
    vi.useFakeTimers();
    const fixture = await load('https://www.twitch.tv/Idreau_');
    const button = buttonOf(fixture);

    button.dispatchEvent(mouse(fixture, 'click', 1));
    button.dispatchEvent(mouse(fixture, 'click', 2));
    button.dispatchEvent(mouse(fixture, 'dblclick', 2));
    await vi.advanceTimersByTimeAsync(600);

    expect(sentQuick(fixture)).toEqual([]);
    const url = fixture.doc.querySelector<HTMLInputElement>('#lce-compose-modal-url');
    expect(url?.value).toBe('https://www.twitch.tv/idreau_');
  });

  it('envoie la composition avec son texte, comme source twitch', async () => {
    vi.useFakeTimers();
    const fixture = await load('https://www.twitch.tv/Idreau_');
    const button = buttonOf(fixture);

    button.dispatchEvent(mouse(fixture, 'dblclick', 2));
    await vi.advanceTimersByTimeAsync(50);
    fixture.doc.querySelector<HTMLTextAreaElement>('#lce-compose-modal-text')!.value = 'regardez ça';
    fixture.doc.querySelector<HTMLButtonElement>('[data-lce-compose-submit]')!.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);

    const composed = fixture.runtimeSend.mock.calls
      .map(([message]) => message as Record<string, unknown>)
      .filter((message) => message.type === 'lce/send-compose');
    expect(composed).toHaveLength(1);
    expect(composed[0]).toMatchObject({
      url: 'https://www.twitch.tv/idreau_',
      source: 'twitch',
      text: 'regardez ça',
      forceRefresh: false,
      saveToBoard: false,
    });
    expect(composed[0].durationSec, 'sans durée choisie, le champ est omis').toBeUndefined();
    expect(button.classList.contains('is-success')).toBe(true);
    expect(toastOf(fixture)?.className).toContain('lce-toast-success');
  });

  it('nomme Twitch dans la fenêtre de composition', async () => {
    vi.useFakeTimers();
    const fixture = await load();

    buttonOf(fixture).dispatchEvent(mouse(fixture, 'dblclick', 2));
    await vi.advanceTimersByTimeAsync(50);

    expect(fixture.doc.querySelector('.lce-compose-modal-source')?.textContent).toBe('Source: Twitch');
  });

  it('refuse une adresse saisie dans la composition qui n’est pas une chaîne Twitch', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);

    button.dispatchEvent(mouse(fixture, 'dblclick', 2));
    await vi.advanceTimersByTimeAsync(50);
    fixture.doc.querySelector<HTMLInputElement>('#lce-compose-modal-url')!.value =
      'https://www.youtube.com/watch?v=dQw4w9WgXcQ';
    fixture.doc.querySelector<HTMLButtonElement>('[data-lce-compose-submit]')!.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);

    expect(composedOf(fixture)).toEqual([]);
    expect(button.title).toBe('URL Twitch invalide.');
    expect(button.classList.contains('is-error')).toBe(true);
  });

  it('dit que la chaîne est introuvable au double-clic hors d’une chaîne, sans ouvrir la composition', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    fixture.win.happyDOM.setURL('https://www.twitch.tv/directory');

    button.dispatchEvent(mouse(fixture, 'dblclick', 2));
    await vi.advanceTimersByTimeAsync(50);

    expect(fixture.doc.querySelector('#lce-compose-modal-overlay')).toBeNull();
    expect(button.title).toBe('Impossible de détecter la chaîne Twitch affichée.');
    expect(button.classList.contains('is-error')).toBe(true);
  });

  it('n’envoie rien au troisième clic d’un triple clic', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);

    button.dispatchEvent(mouse(fixture, 'click', 1));
    button.dispatchEvent(mouse(fixture, 'click', 2));
    button.dispatchEvent(mouse(fixture, 'dblclick', 2));
    button.dispatchEvent(mouse(fixture, 'click', 3));
    await vi.advanceTimersByTimeAsync(600);

    expect(sentQuick(fixture)).toEqual([]);
  });

  it('ne lance pas la composition pendant un envoi', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    answerSends(fixture, () => new Promise<Reply>(() => undefined));

    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(300);
    button.dispatchEvent(mouse(fixture, 'dblclick', 2));
    await vi.advanceTimersByTimeAsync(50);

    expect(fixture.doc.querySelector('#lce-compose-modal-overlay')).toBeNull();
  });
});

describe('bouton Twitch — habillage et autorisation', () => {
  it('porte les classes que sa feuille de style habille, sans état au repos', async () => {
    const fixture = await load();
    const button = buttonOf(fixture);
    const slot = fixture.doc.querySelector(SLOT_SELECTOR)!;
    const styles = fixture.doc.querySelectorAll('#lce-twitch-style');

    expect(styles).toHaveLength(1);
    expect(button.className).toBe('lce-button-twitch');
    expect(button.type).toBe('button');
    expect(slot.className).toBe('lce-twitch-slot');
    expect(styles[0].textContent).toContain(`.${button.className}`);
    expect(styles[0].textContent).toContain(`.${slot.className}`);
  });

  it.each([
    ['refuse', { ok: false, hasSettings: true }],
    ['répond dans un format inattendu', { ok: true, hasSettings: 'oui' }],
    ['ne répond rien', undefined],
  ])('n’apparaît pas quand le service worker %s', async (_case, authState) => {
    const fixture = await loadSite('twitch', { authState });
    fixtures.push(fixture);

    expect(fixture.doc.querySelector(BUTTON_SELECTOR)).toBeNull();
  });

  it('ne redemande pas l’autorisation à chaque passage, mais la revérifie après 1,5 s', async () => {
    const fixture = await load();
    const clock = shiftClock();
    const checksAfterLoad = authChecks(fixture);

    // Le slot est écarté : son retour prouve que le passage a eu lieu.
    fixture.doc.body.appendChild(fixture.doc.querySelector(SLOT_SELECTOR)!);
    await waitForRescan(fixture);
    expect(fixture.doc.querySelector(SLOT_SELECTOR)?.nextElementSibling?.getAttribute('data-a-target')).toBe(
      'share-button',
    );
    expect(authChecks(fixture)).toBe(checksAfterLoad);

    clock.advance(1600);
    mutate(fixture);
    await waitForRescan(fixture);
    expect(authChecks(fixture)).toBe(checksAfterLoad + 1);
  });

  it('revérifie l’autorisation dès que 1,5 s exactement sont passées', async () => {
    const fixture = await load();
    const now = vi.spyOn(Date, 'now');
    const start = Date.now() + 10_000;

    // Horloge figée : la vérification précédente date de `start` au milliseconde près.
    now.mockReturnValue(start);
    mutate(fixture);
    await waitForRescan(fixture);
    const checksAtStart = authChecks(fixture);

    now.mockReturnValue(start + 1499);
    mutate(fixture);
    await waitForRescan(fixture);
    expect(authChecks(fixture)).toBe(checksAtStart);

    now.mockReturnValue(start + 1500);
    mutate(fixture);
    await waitForRescan(fixture);
    expect(authChecks(fixture)).toBe(checksAtStart + 1);
  });

  it('retire le bouton quand le contexte de l’extension est invalidé', async () => {
    const fixture = await load();
    const clock = shiftClock();
    fixture.runtimeSend.mockRejectedValue(new Error('Extension context invalidated'));

    clock.advance(1600);
    mutate(fixture);
    await waitForRescan(fixture);

    expect(fixture.doc.querySelector(SLOT_SELECTOR)).toBeNull();
  });

  it('ne déplace pas le bouton quand il est déjà à sa place', async () => {
    const fixture = await load();
    const watch = watchChildChanges(fixture, fixture.doc.querySelector('.channel-actions')!);

    mutate(fixture);
    await waitForRescan(fixture);

    expect(watch.stop()).toEqual([]);
  });
});

describe('bouton Twitch — toasts du service worker', () => {
  it.each([
    ['success', 'lce-toast-success'],
    ['info', 'lce-toast-info'],
    ['error', 'lce-toast-error'],
    ['inconnu', 'lce-toast-error'],
  ])('affiche un toast de niveau %s', async (level, className) => {
    const fixture = await load();

    receive(fixture, { type: 'lce/show-toast', level, message: 'Direct envoyé' });

    expect(toastOf(fixture)?.textContent).toBe('Direct envoyé');
    expect(toastOf(fixture)?.className).toContain(className);
  });

  it.each([
    ['un autre message', { type: 'lce/other', message: 'Direct envoyé' }],
    ['un toast sans texte', { type: 'lce/show-toast', level: 'info', message: '   ' }],
    ['un toast dont le texte n’est pas une chaîne', { type: 'lce/show-toast', level: 'info', message: 42 }],
  ])('n’affiche rien pour %s', async (_case, message) => {
    const fixture = await load();

    receive(fixture, message);

    expect(toastOf(fixture)).toBeNull();
  });
});

describe('bouton Twitch — bulle du maintien', () => {
  it('envoie le texte de la bulle sans rafraîchissement forcé ni enregistrement', async () => {
    vi.useFakeTimers();
    const fixture = await load('https://www.twitch.tv/Idreau_');

    await longPress(fixture, buttonOf(fixture));
    await submitPopover(fixture, 'un message');

    const composed = composedOf(fixture);
    expect(composed).toHaveLength(1);
    expect(composed[0]).toMatchObject({
      url: 'https://www.twitch.tv/idreau_',
      source: 'twitch',
      text: 'un message',
      forceRefresh: false,
      saveToBoard: false,
    });
    expect(composed[0].durationSec).toBeUndefined();
  });

  it('n’envoie pas le direct au clic qui termine le maintien', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);

    await longPress(fixture, button);
    button.dispatchEvent(mouse(fixture, 'click'));
    await vi.advanceTimersByTimeAsync(600);

    expect(sentQuick(fixture)).toEqual([]);
  });

  it('garde la bulle ouverte avec le refus du serveur', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    answerSends(fixture, () => ({ ok: false, message: 'Aucun direct en cours' }));

    await longPress(fixture, buttonOf(fixture));
    await submitPopover(fixture, 'un message');

    expect(popoverOf(fixture)?.querySelector('.lce-compose-popover-error')?.textContent).toBe('Aucun direct en cours');
  });

  it('refuse d’envoyer la bulle pendant un envoi déjà en cours', async () => {
    vi.useFakeTimers();
    const fixture = await load();
    const button = buttonOf(fixture);
    answerSends(fixture, () => new Promise<Reply>(() => undefined));

    await longPress(fixture, button);
    button.disabled = true;
    await submitPopover(fixture, 'un message');

    expect(composedOf(fixture)).toEqual([]);
    expect(popoverOf(fixture)?.querySelector('.lce-compose-popover-error')?.textContent).toBe('Envoi déjà en cours...');
  });
});
