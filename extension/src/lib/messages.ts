import { isRecord, toNonEmptyString } from './utils';

export type ToastLevel = 'success' | 'error' | 'info';
export type SendSource = 'youtube' | 'tiktok' | 'twitter' | 'twitch' | 'context-menu' | 'popup';

export const MESSAGE_TYPES = {
  SEND_QUICK: 'lce/send-quick',
  SEND_COMPOSE: 'lce/send-compose',
  GET_COMPOSE_STATE: 'lce/get-compose-state',
  GET_AUTH_STATE: 'lce/get-auth-state',
  GET_ACTIVE_MEDIA_URL: 'lce/get-active-media-url',
  TIKTOK_SYNC_ACTIVE_ITEM: 'lce/tiktok-sync-active-item',
  TIKTOK_GET_CAPTURED_URL: 'lce/tiktok-get-captured-url',
  GET_THEME_PREFERENCE: 'lce/theme:get',
  THEME_PREFERENCE_CHANGED: 'lce/theme:changed',
  SHOW_TOAST: 'lce/show-toast'
} as const;

export interface SendQuickRequestMessage {
  type: (typeof MESSAGE_TYPES)['SEND_QUICK'];
  url: string;
  source: SendSource;
}

export interface SendComposeRequestMessage {
  type: (typeof MESSAGE_TYPES)['SEND_COMPOSE'];
  url: string;
  source?: SendSource;
  text?: string;
  forceRefresh?: boolean;
  saveToBoard?: boolean;
  durationSec?: number;
}

export interface GetComposeStateRequestMessage {
  type: (typeof MESSAGE_TYPES)['GET_COMPOSE_STATE'];
}

export interface GetAuthStateRequestMessage {
  type: (typeof MESSAGE_TYPES)['GET_AUTH_STATE'];
}

export interface GetActiveMediaUrlRequestMessage {
  type: (typeof MESSAGE_TYPES)['GET_ACTIVE_MEDIA_URL'];
}

export interface TikTokSyncActiveItemRequestMessage {
  type: (typeof MESSAGE_TYPES)['TIKTOK_SYNC_ACTIVE_ITEM'];
  itemId: string | null;
  url: string | null;
}

export interface TikTokGetCapturedUrlRequestMessage {
  type: (typeof MESSAGE_TYPES)['TIKTOK_GET_CAPTURED_URL'];
  domUrl?: string | null;
}

export interface GetThemePreferenceRequestMessage {
  type: (typeof MESSAGE_TYPES)['GET_THEME_PREFERENCE'];
}

export interface ThemePreferenceChangedMessage {
  type: (typeof MESSAGE_TYPES)['THEME_PREFERENCE_CHANGED'];
  preference: 'dark' | 'light' | 'system';
}

export interface ShowToastMessage {
  type: (typeof MESSAGE_TYPES)['SHOW_TOAST'];
  level: ToastLevel;
  message: string;
}

export type BackgroundRequestMessage =
  | SendQuickRequestMessage
  | SendComposeRequestMessage
  | GetComposeStateRequestMessage
  | GetAuthStateRequestMessage
  | GetActiveMediaUrlRequestMessage
  | TikTokSyncActiveItemRequestMessage
  | TikTokGetCapturedUrlRequestMessage
  | GetThemePreferenceRequestMessage;

export interface ActionResponse {
  ok: boolean;
  message: string;
  jobId: string | null;
  errorCode?: string;
}

export interface ComposeStateResponse {
  ok: boolean;
  message?: string;
  url: string;
  text: string;
  forceRefresh: boolean;
  saveToBoard: boolean;
  hasSettings: boolean;
  settingsError: string | null;
  draftSource: string | null;
}

export interface ActiveMediaUrlResponse {
  ok: boolean;
  url: string | null;
}

const asNullableTrimmedString = (value: unknown): string | null => {
  if (value === null || value === undefined) {
    return null;
  }

  return toNonEmptyString(value);
};

const isValidSendSource = (value: unknown): value is SendSource => {
  return (
    value === 'youtube' ||
    value === 'tiktok' ||
    value === 'twitter' ||
    value === 'twitch' ||
    value === 'context-menu' ||
    value === 'popup'
  );
};

export const isSendQuickRequest = (value: unknown): value is SendQuickRequestMessage => {
  if (!isRecord(value) || value.type !== MESSAGE_TYPES.SEND_QUICK) {
    return false;
  }

  return !!toNonEmptyString(value.url) && isValidSendSource(value.source);
};

export const isSendComposeRequest = (value: unknown): value is SendComposeRequestMessage => {
  if (!isRecord(value) || value.type !== MESSAGE_TYPES.SEND_COMPOSE) {
    return false;
  }

  if (!toNonEmptyString(value.url)) {
    return false;
  }

  if (value.source !== undefined && !isValidSendSource(value.source)) {
    return false;
  }

  if (value.saveToBoard !== undefined && typeof value.saveToBoard !== 'boolean') {
    return false;
  }

  if (value.durationSec !== undefined && typeof value.durationSec !== 'number') {
    return false;
  }

  return true;
};

export const isGetComposeStateRequest = (value: unknown): value is GetComposeStateRequestMessage => {
  return isRecord(value) && value.type === MESSAGE_TYPES.GET_COMPOSE_STATE;
};

export const isGetAuthStateRequest = (value: unknown): value is GetAuthStateRequestMessage => {
  return isRecord(value) && value.type === MESSAGE_TYPES.GET_AUTH_STATE;
};

export const isGetActiveMediaUrlRequest = (value: unknown): value is GetActiveMediaUrlRequestMessage => {
  return isRecord(value) && value.type === MESSAGE_TYPES.GET_ACTIVE_MEDIA_URL;
};

export const isTikTokSyncActiveItemRequest = (value: unknown): value is TikTokSyncActiveItemRequestMessage => {
  if (!isRecord(value) || value.type !== MESSAGE_TYPES.TIKTOK_SYNC_ACTIVE_ITEM) {
    return false;
  }

  const itemId = asNullableTrimmedString(value.itemId);
  const url = asNullableTrimmedString(value.url);

  return (
    (itemId === null || typeof itemId === 'string') &&
    (url === null || typeof url === 'string')
  );
};

export const isTikTokGetCapturedUrlRequest = (value: unknown): value is TikTokGetCapturedUrlRequestMessage => {
  if (!isRecord(value) || value.type !== MESSAGE_TYPES.TIKTOK_GET_CAPTURED_URL) {
    return false;
  }

  const domUrlRaw = value.domUrl;

  return domUrlRaw === undefined || domUrlRaw === null || typeof domUrlRaw === 'string';
};

export const isBackgroundRequestMessage = (value: unknown): value is BackgroundRequestMessage => {
  return (
    isSendQuickRequest(value) ||
    isSendComposeRequest(value) ||
    isGetComposeStateRequest(value) ||
    isGetAuthStateRequest(value) ||
    isGetActiveMediaUrlRequest(value) ||
    isTikTokSyncActiveItemRequest(value) ||
    isTikTokGetCapturedUrlRequest(value) ||
    isGetThemePreferenceRequest(value)
  );
};

export const isGetThemePreferenceRequest = (value: unknown): value is GetThemePreferenceRequestMessage => {
  return isRecord(value) && value.type === MESSAGE_TYPES.GET_THEME_PREFERENCE;
};

export const isThemePreferenceChangedMessage = (value: unknown): value is ThemePreferenceChangedMessage => {
  return (
    isRecord(value) &&
    value.type === MESSAGE_TYPES.THEME_PREFERENCE_CHANGED &&
    (value.preference === 'dark' || value.preference === 'light' || value.preference === 'system')
  );
};

export const isShowToastMessage = (value: unknown): value is ShowToastMessage => {
  if (!isRecord(value) || value.type !== MESSAGE_TYPES.SHOW_TOAST) {
    return false;
  }

  const message = toNonEmptyString(value.message);
  if (!message) {
    return false;
  }

  return value.level === 'success' || value.level === 'error' || value.level === 'info';
};
