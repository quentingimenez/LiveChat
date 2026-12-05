// Pairing of the Android app from « Mon profil »: the two links the board
// shows as QR codes. Pure helpers, testable outside the DOM.

// Stable address of the latest published APK (rolling `android-latest`
// release, written by .github/workflows/android.yml).
export const ANDROID_APK_URL =
  'https://github.com/quentingimenez/LiveChat/releases/download/android-latest/livechat-android.apk';

// The same alphabet and length limit the app accepts (android/core, Pairing.kt).
const CODE = /^[A-Za-z0-9]{1,32}$/;

/**
 * The link the app reads from the pairing QR code:
 * `livechat://pair?server=<server address>&code=<code>`.
 * Returns null when the app would refuse it: it only talks to an `https://`
 * server, and a code is 1 to 32 letters or digits.
 */
export function androidPairingLink(apiBaseUrl, code) {
  const server = typeof apiBaseUrl === 'string' ? apiBaseUrl.trim().replace(/\/+$/, '') : '';
  const value = typeof code === 'string' ? code.trim() : '';
  if (!/^https:\/\/[^\s/?#]+/i.test(server) || !CODE.test(value)) {
    return null;
  }
  return `livechat://pair?server=${encodeURIComponent(server)}&code=${encodeURIComponent(value.toUpperCase())}`;
}
