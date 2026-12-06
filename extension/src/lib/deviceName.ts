// Name under which this installed extension pairs with a LiveChat server.
//
// The server replaces an earlier pairing that carries the same name, and no
// other one: the install id lets this browser replace its own pairing when it
// pairs again, without revoking the member's other browsers.

const INSTALL_ID_STORAGE_KEY = 'lce.install-id.v1';
const INSTALL_ID_PATTERN = /^[0-9a-f]{6}$/;

export const DEVICE_NAME_PREFIX = 'Extension - ';

/** Browser family read from a user agent string. */
export const browserNameFromUserAgent = (userAgent: string): string => {
  // Order matters: Edge and Opera also announce Chrome, every one announces Safari.
  if (/\bFirefox\//.test(userAgent)) {
    return 'Firefox';
  }
  if (/\bEdg\//.test(userAgent)) {
    return 'Edge';
  }
  if (/\bOPR\//.test(userAgent)) {
    return 'Opera';
  }
  if (/\bChrome\//.test(userAgent)) {
    return 'Chrome';
  }
  return 'Navigateur';
};

/** `Extension - <browser> - <install id>`. */
export const buildDeviceName = (userAgent: string, installId: string): string => {
  return `${DEVICE_NAME_PREFIX}${browserNameFromUserAgent(userAgent)} - ${installId}`;
};

const newInstallId = (): string => {
  const bytes = crypto.getRandomValues(new Uint8Array(3));
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
};

/**
 * Id of this installation: created on first call, then read back unchanged.
 * A stored value of another shape is replaced.
 */
export const getInstallId = async (): Promise<string> => {
  const payload = await browser.storage.local.get(INSTALL_ID_STORAGE_KEY);
  const stored: unknown = payload[INSTALL_ID_STORAGE_KEY];

  if (typeof stored === 'string' && INSTALL_ID_PATTERN.test(stored)) {
    return stored;
  }

  const installId = newInstallId();
  await browser.storage.local.set({ [INSTALL_ID_STORAGE_KEY]: installId });
  return installId;
};

/** Device name this installation sends when it pairs. */
export const getDeviceName = async (userAgent: string): Promise<string> => {
  return buildDeviceName(userAgent, await getInstallId());
};
