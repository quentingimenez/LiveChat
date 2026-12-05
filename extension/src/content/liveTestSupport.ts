// Aide de test (non expédiée) commune aux tests des pages de direct : clic réel
// sur le bouton injecté et lecture de ce qui part vers le service worker.
import { expect, vi } from 'vitest';
import { trusted, type SiteFixture } from './testSupport';

interface RuntimeMessage {
  type: string;
  url?: string;
  source?: string;
}

export const sentQuick = (fixture: SiteFixture): Array<{ url?: string; source?: string }> =>
  fixture.runtimeSend.mock.calls
    .map(([message]) => message as RuntimeMessage)
    .filter((message) => message.type === 'lce/send-quick')
    .map(({ url, source }) => ({ url, source }));

export const clickAndWaitForSend = async (fixture: SiteFixture, selector: string): Promise<void> => {
  const button = fixture.doc.querySelector<HTMLButtonElement>(selector);
  expect(button, 'le bouton LiveChat n’est pas injecté').not.toBeNull();
  button!.dispatchEvent(trusted(new fixture.win.MouseEvent('click', { bubbles: true, cancelable: true })));
  // Le clic simple attend 260 ms un éventuel double-clic avant d'envoyer.
  await new Promise<void>((resolve) => {
    setTimeout(resolve, 450);
  });
};

/**
 * Note les nœuds ajoutés ou retirés sous `root` ; `stop` rend ceux relevés.
 * Un rescan qui n'a rien à changer ne doit toucher à rien : sur une vraie page,
 * déplacer le bouton à chaque passage relancerait le scan sans fin.
 */
export const watchChildChanges = (fixture: SiteFixture, root: Node): { stop: () => MutationRecord[] } => {
  const records: MutationRecord[] = [];
  const Observer = fixture.win.MutationObserver as unknown as typeof MutationObserver;
  const observer = new Observer((batch) => {
    records.push(...batch);
  });
  observer.observe(root, { childList: true, subtree: true });

  return {
    stop: () => {
      records.push(...observer.takeRecords());
      observer.disconnect();
      return records;
    },
  };
};

/**
 * Compte les déplacements de nœuds demandés au DOM (`after`, `before`,
 * `prepend`, `append`). happy-dom ne signale pas à un MutationObserver un nœud
 * replacé là où il est déjà ; un navigateur, si, et le scan repartirait.
 */
export const countDomMoves = (fixture: SiteFixture): (() => number) => {
  type Mover = Record<'after' | 'before' | 'prepend' | 'append', (...nodes: unknown[]) => void>;
  const prototype = (fixture.win as unknown as { Element: { prototype: Mover } }).Element.prototype;
  const spies = (['after', 'before', 'prepend', 'append'] as const).map((method) => vi.spyOn(prototype, method));

  return () => {
    const calls = spies.reduce((total, spy) => total + spy.mock.calls.length, 0);
    spies.forEach((spy) => spy.mockRestore());
    return calls;
  };
};

/** Laisse passer un rescan : budget de 150 ms après une mutation, puis une frame. */
export const waitForRescan = async (fixture: SiteFixture): Promise<void> => {
  await new Promise<void>((resolve) => {
    setTimeout(resolve, 300);
  });
  for (let index = 0; index < 4; index += 1) {
    await new Promise<void>((resolve) => fixture.win.requestAnimationFrame(() => resolve()));
    for (let microtask = 0; microtask < 12; microtask += 1) {
      await Promise.resolve();
    }
  }
};
