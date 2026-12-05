// Bouton LiveChat sur la page d'une chaîne Twitch (`twitch.tv/<chaîne>`), là où
// se regarde son direct. Il se range avant le bouton Partager, dans la rangée
// d'icônes sous le lecteur (DOM relevé en décembre 2026).
//
// La cible est toujours l'adresse de la page au moment du clic : Twitch change
// de chaîne sans recharger la page, et rien d'autre que l'adresse ne dit quelle
// chaîne est affichée.
import { renderButtonContent, setButtonLabel, type InjectedButtonState } from './brand-logo';
import { openComposeModal, type ComposeSubmitPayload, type ComposeSubmitResult } from './composeModal';
import { initInpageTheme } from './inpage-theme';
import { TWITCH_BUTTON_LOGO_SIZE_PX, twitchInpageStyles } from './inpage-styles';
import { startObservedScanner } from './scan-scheduler';
import { onTrustedPageEvent, resolveAllowedActionTarget } from './shared';
import {
  attachLongPressCompose,
  buttonResetTimers,
  clearButtonClickTimer,
  clearButtonResetTimer,
  isAuthStateResponse,
  isShowToastPayload,
  scheduleSingleClickAction,
  showToast,
  type ToastLevel,
} from './shared-core';

const STYLE_ID = 'lce-twitch-style';
const BUTTON_ATTRIBUTE = 'data-lce-twitch-button';
const SLOT_ATTRIBUTE = 'data-lce-twitch-slot';
const SHARE_BUTTON_SELECTOR = '[data-a-target="share-button"]';
const DEFAULT_BUTTON_TITLE = 'Envoyer ce direct Twitch vers LiveChat';
const NO_CHANNEL_MESSAGE = 'Impossible de détecter la chaîne Twitch affichée.';
const AUTH_STATUS_CACHE_MS = 1500;

type ActionResult = { ok: boolean; message: string };

const injectStyles = (): void => {
  const styleNode = document.createElement('style');
  styleNode.id = STYLE_ID;
  styleNode.textContent = twitchInpageStyles;
  document.head.appendChild(styleNode);
};

// `browser.runtime` lève une erreur quand le contexte de l'extension est
// invalidé (rechargement de l'extension) : chaque accès est sous `try`.
let authState: { checkedAt: number; hasSettings: boolean } | null = null;

const hasExtensionAuth = async (): Promise<boolean> => {
  if (authState && Date.now() - authState.checkedAt < AUTH_STATUS_CACHE_MS) {
    return authState.hasSettings;
  }

  let hasSettings = false;

  try {
    const response: unknown = await browser.runtime.sendMessage({ type: 'lce/get-auth-state' });
    hasSettings = isAuthStateResponse(response) && response.ok && response.hasSettings;
  } catch {
    // Contexte d'extension invalidé : pas de bouton.
  }

  authState = { checkedAt: Date.now(), hasSettings };
  return hasSettings;
};

const registerToastListener = (): void => {
  try {
    browser.runtime.onMessage.addListener((message: unknown) => {
      if (!isShowToastPayload(message) || typeof message.message !== 'string') {
        return;
      }

      const level: ToastLevel =
        message.level === 'success' ? 'success' : message.level === 'info' ? 'info' : 'error';
      showToast(level, message.message);
    });
  } catch {
    // Contexte d'extension invalidé pendant un rechargement.
  }
};

const currentChannelUrl = (): string | null => resolveAllowedActionTarget('twitch', window.location.href);

/** `url` peut venir du champ de la fenêtre de composition : elle est revalidée. */
const sendToBackground = async (url: string, message: Record<string, unknown>): Promise<ActionResult> => {
  const targetUrl = resolveAllowedActionTarget('twitch', url);

  if (!targetUrl) {
    return { ok: false, message: 'URL Twitch invalide.' };
  }

  try {
    const response = (await browser.runtime.sendMessage({ ...message, url: targetUrl, source: 'twitch' })) as {
      ok?: unknown;
      message?: unknown;
    };

    if (!response || typeof response.ok !== 'boolean' || typeof response.message !== 'string') {
      return { ok: false, message: 'Réponse invalide du service worker.' };
    }

    return { ok: response.ok, message: response.message };
  } catch (error) {
    return {
      ok: false,
      message: error instanceof Error ? error.message : 'Erreur de communication avec le service worker.',
    };
  }
};

const sendCompose = (payload: ComposeSubmitPayload): Promise<ComposeSubmitResult> =>
  sendToBackground(payload.url, {
    type: 'lce/send-compose',
    text: payload.text,
    forceRefresh: payload.forceRefresh,
    saveToBoard: payload.saveToBoard,
    durationSec: payload.durationSec ?? undefined,
  });

const setButtonState = (button: HTMLButtonElement, state: InjectedButtonState, title?: string): void => {
  clearButtonResetTimer(button);
  button.classList.remove('is-loading', 'is-success', 'is-error');
  renderButtonContent(button, state, TWITCH_BUTTON_LOGO_SIZE_PX);

  if (state !== 'idle') {
    button.classList.add(`is-${state}`);
  }

  setButtonLabel(button, title || DEFAULT_BUTTON_TITLE);
};

const resetButtonStateLater = (button: HTMLButtonElement): void => {
  clearButtonResetTimer(button);
  buttonResetTimers.set(
    button,
    window.setTimeout(() => {
      buttonResetTimers.delete(button);
      setButtonState(button, 'idle');
    }, 2200),
  );
};

const showResult = (button: HTMLButtonElement, result: ActionResult): void => {
  setButtonState(button, result.ok ? 'success' : 'error', result.message);
  resetButtonStateLater(button);

  if (!result.ok) {
    showToast('error', result.message);
  }
};

/** Envoie la chaîne affichée ; rend le résultat, déjà montré sur le bouton. */
const runSend = async (
  button: HTMLButtonElement,
  send: (url: string) => Promise<ActionResult>,
): Promise<ActionResult> => {
  button.disabled = true;
  setButtonState(button, 'loading', 'Envoi en cours...');

  try {
    const url = currentChannelUrl();
    const result = url ? await send(url) : { ok: false, message: NO_CHANNEL_MESSAGE };
    showResult(button, result);
    return result;
  } finally {
    window.setTimeout(() => {
      button.disabled = false;
    }, 300);
  }
};

const createActionButton = (): HTMLButtonElement => {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'lce-button-twitch';
  button.toggleAttribute(BUTTON_ATTRIBUTE, true);
  setButtonState(button, 'idle');

  const longPressCompose = attachLongPressCompose({
    button,
    onSubmit: async (text) => {
      if (button.disabled) {
        throw new Error('Envoi déjà en cours...');
      }

      const result = await runSend(button, (url) =>
        sendCompose({ url, text, forceRefresh: false, saveToBoard: false, durationSec: null }),
      );

      if (!result.ok) {
        throw new Error(result.message);
      }
    },
  });

  onTrustedPageEvent<MouseEvent>(button, 'click', (event) => {
    event.preventDefault();
    event.stopPropagation();

    if (event.detail > 1 || longPressCompose.consumeSuppressedClick()) {
      return;
    }

    longPressCompose.closePopover();

    scheduleSingleClickAction(button, () => {
      void runSend(button, (url) => sendToBackground(url, { type: 'lce/send-quick' }));
    });
  });

  onTrustedPageEvent<MouseEvent>(button, 'dblclick', (event) => {
    event.preventDefault();
    event.stopPropagation();
    clearButtonClickTimer(button);

    if (button.disabled) {
      return;
    }

    const url = currentChannelUrl();

    if (!url) {
      showResult(button, { ok: false, message: NO_CHANNEL_MESSAGE });
      return;
    }

    openComposeModal({
      initialUrl: url,
      sourceLabel: 'Twitch',
      onSubmit: sendCompose,
      onSuccess: (message) => {
        showResult(button, { ok: true, message });
        showToast('success', message);
      },
      onError: (message) => showResult(button, { ok: false, message }),
    });
  });

  return button;
};

// Un seul slot, créé au chargement et gardé hors de la page tant qu'aucune
// chaîne n'est affichée : Twitch reconstruit la rangée d'icônes en changeant de
// chaîne, le même bouton y est alors replacé.
const createSlot = (): HTMLDivElement => {
  const node = document.createElement('div');
  node.className = 'lce-twitch-slot';
  node.toggleAttribute(SLOT_ATTRIBUTE, true);
  node.appendChild(createActionButton());
  return node;
};

injectStyles();
const slot = createSlot();

const scanTwitchPage = async (): Promise<void> => {
  const shareButton =
    (await hasExtensionAuth()) && currentChannelUrl() ? document.querySelector(SHARE_BUTTON_SELECTOR) : null;

  if (!shareButton) {
    slot.remove();
    return;
  }

  // Sans ce test, chaque passage déplacerait le slot et relancerait le scan.
  if (slot.nextElementSibling !== shareButton) {
    shareButton.before(slot);
  }
};

void initInpageTheme();
registerToastListener();
startObservedScanner(scanTwitchPage);
