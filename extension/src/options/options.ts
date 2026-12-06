import {
  ensureApiPermissionTransition,
  getSettings,
  hasApiHostPermission,
  normalizeSettingsInput,
  removePreviousApiHostPermission,
  requestApiHostPermission,
  saveSettings,
  type ExtensionSettings,
} from '../lib/settings';
import { getDeviceName } from '../lib/deviceName';
import { redactSecrets } from '../lib/redact';
import { normalizeApiUrl } from '../lib/url';
import {
  applyThemePreference,
  initTheme,
  normalizeThemePreference,
  readThemePreference,
  saveThemePreference,
} from '../lib/theme';
import { toNonEmptyString } from '../lib/utils';
import '../styles/options.css';
import '../styles/theme-light.css';

interface PairingConsumeSuccessResponse {
  apiBaseUrl?: unknown;
  ingestApiToken?: unknown;
  guildId?: unknown;
}

interface PairingConsumeErrorResponse {
  error?: unknown;
  message?: unknown;
}

type PairingConsumeResponse = PairingConsumeSuccessResponse & PairingConsumeErrorResponse;

const pairingForm = document.getElementById('pairing-form') as HTMLFormElement;
const manualForm = document.getElementById('options-form') as HTMLFormElement;
const pairingCodeInput = document.getElementById('pairing-code') as HTMLInputElement;
const pairButton = document.getElementById('pair-button') as HTMLButtonElement;
const apiUrlInput = document.getElementById('api-url') as HTMLInputElement;
const ingestTokenInput = document.getElementById('ingest-token') as HTMLInputElement;
const guildIdInput = document.getElementById('guild-id') as HTMLInputElement;
const permissionStateNode = document.getElementById('permission-state') as HTMLParagraphElement;
const saveButton = document.getElementById('save-button') as HTMLButtonElement;
const testButton = document.getElementById('test-button') as HTMLButtonElement;
const statusNode = document.getElementById('options-status') as HTMLParagraphElement;
const themeSelect = document.getElementById('theme-select') as HTMLSelectElement | null;

const STATUS_CLASS_MAP = {
  info: 'status-info',
  success: 'status-success',
  error: 'status-error',
  warning: 'status-warning',
} as const;

const parseJsonBody = <T>(rawBody: string): T | null => {
  const normalized = rawBody.trim();

  if (!normalized) {
    return null;
  }

  try {
    return JSON.parse(normalized) as T;
  } catch {
    return null;
  }
};

const setStatus = (message: string, variant: keyof typeof STATUS_CLASS_MAP): void => {
  statusNode.textContent = message;
  statusNode.classList.remove('hidden', 'status-info', 'status-success', 'status-error', 'status-warning');
  statusNode.classList.add(STATUS_CLASS_MAP[variant]);
};

const clearStatus = (): void => {
  statusNode.textContent = '';
  statusNode.classList.add('hidden');
};

const withBusyState = (busy: boolean, action: 'save' | 'test' | 'pair' = 'save'): void => {
  saveButton.disabled = busy;
  testButton.disabled = busy;
  pairButton.disabled = busy;
  saveButton.textContent = busy && action === 'save' ? 'Enregistrement...' : 'Enregistrer';
  testButton.textContent = busy && action === 'test' ? 'Test...' : 'Tester';
  pairButton.textContent = busy && action === 'pair' ? 'Connexion...' : 'Connecter';
};

const readApiUrl = (): string => toNonEmptyString(apiUrlInput.value) || '';

const applySettingsToForm = (settings: ExtensionSettings): void => {
  apiUrlInput.value = settings.apiUrl;
  ingestTokenInput.value = settings.ingestToken;
  guildIdInput.value = settings.guildId;
};

const collectSettingsFromForm = (): Partial<ExtensionSettings> => {
  return {
    apiUrl: readApiUrl(),
    ingestToken: ingestTokenInput.value,
    guildId: guildIdInput.value,
  };
};

const refreshPermissionState = async (): Promise<void> => {
  const rawApiUrl = readApiUrl();

  permissionStateNode.classList.remove('is-granted', 'is-missing');

  if (!rawApiUrl) {
    permissionStateNode.textContent = 'Autorisation de l’adresse : non configurée.';
    return;
  }

  let normalizedApiUrl: string;

  try {
    normalizedApiUrl = normalizeApiUrl(rawApiUrl);
  } catch {
    permissionStateNode.textContent = 'Autorisation de l’adresse : URL invalide.';
    return;
  }

  const hasPermission = await hasApiHostPermission(normalizedApiUrl);
  const origin = new URL(normalizedApiUrl).origin;

  permissionStateNode.textContent = hasPermission
    ? `Autorisation de l’adresse : accordée (${origin})`
    : `Autorisation de l’adresse : manquante (${origin})`;
  permissionStateNode.classList.add(hasPermission ? 'is-granted' : 'is-missing');
};

const resolvePairingApiUrl = (): string => {
  const rawApiUrl = readApiUrl();

  if (!rawApiUrl) {
    throw new Error('L’adresse du serveur est obligatoire avant l’appairage (racine, sans /overlay ni /ingest).');
  }

  return normalizeApiUrl(rawApiUrl);
};

const loadExistingSettings = async (): Promise<void> => {
  const existingSettings = await getSettings();

  if (!existingSettings) {
    await refreshPermissionState();
    return;
  }

  applySettingsToForm(existingSettings);
  await refreshPermissionState();
};

const getPairingFailureMessage = (params: {
  status: number;
  endpoint: string;
  body: PairingConsumeResponse | null;
}) => {
  const { status, endpoint, body } = params;
  const remoteError = toNonEmptyString(body?.error) || toNonEmptyString(body?.message);

  if (status === 403 && body?.error === 'member_banned') {
    return 'Ce compte Discord est banni de la guilde : il ne peut plus appairer d’extension.';
  }

  if (status === 404 && body?.error === 'pairing_code_invalid_or_expired') {
    return 'Code invalide ou expiré. Regénère un code depuis l’overlay (Mon profil → Appairer l’extension navigateur) ou avec /pair-code sur Discord.';
  }

  if (status === 404) {
    return `Endpoint introuvable (${endpoint}). Vérifie que le serveur est à jour et que l’adresse est la racine (sans /overlay ni /ingest).`;
  }

  if (status === 403) {
    return `Échec appairage (403): requête refusée avant le serveur ou par un proxy. Vérifie que l’adresse est la racine et autorise POST ${endpoint}.`;
  }

  if (status === 401) {
    return `Échec appairage (401): accès non autorisé sur ${endpoint}. Vérifie la route exposée côté reverse-proxy.`;
  }

  if (status === 400 && body?.error === 'invalid_payload') {
    return 'Payload d’appairage invalide. Vérifie le code saisi.';
  }

  if (remoteError) {
    return `Échec de l’appairage (${status}): ${remoteError}`;
  }

  return `Échec de l’appairage (${status}) sur ${endpoint}.`;
};

pairingForm.addEventListener('submit', (event) => {
  event.preventDefault();

  void (async () => {
    clearStatus();
    withBusyState(true, 'pair');

    try {
      const pairingCode = toNonEmptyString(pairingCodeInput.value)?.toUpperCase();

      if (!pairingCode) {
        setStatus('Code unique obligatoire.', 'error');
        return;
      }

      const apiUrl = resolvePairingApiUrl();
      const endpoint = `${apiUrl}/ingest/pair/consume`;

      // Firefox n'accorde `permissions.request` que dans le geste utilisateur :
      // aucune attente ne doit précéder cet appel.
      const permissionGranted = await requestApiHostPermission(apiUrl);

      if (!permissionGranted) {
        setStatus('Permission réseau refusée pour ce domaine API.', 'error');
        return;
      }

      const previousSettings = await getSettings();
      // Read after the permission request: Firefox allows no wait before it.
      const deviceName = await getDeviceName(navigator.userAgent);

      const response = await fetch(endpoint, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
        },
        body: JSON.stringify({
          code: pairingCode,
          deviceName,
        }),
      });

      const rawBody = await response.text();
      const body = parseJsonBody<PairingConsumeResponse>(rawBody);

      if (!response.ok) {
        setStatus(
          getPairingFailureMessage({
            status: response.status,
            endpoint,
            body,
          }),
          'error',
        );
        return;
      }

      const normalized = normalizeSettingsInput({
        apiUrl: toNonEmptyString(body?.apiBaseUrl) || apiUrl,
        ingestToken: toNonEmptyString(body?.ingestApiToken) || '',
        guildId: toNonEmptyString(body?.guildId) || '',
      });

      if (!normalized.ok) {
        setStatus(`Réponse appairage invalide: ${normalized.message}`, 'error');
        return;
      }

      const normalizedPermissionGranted = await hasApiHostPermission(normalized.value.apiUrl);

      if (!normalizedPermissionGranted) {
        apiUrlInput.value = normalized.value.apiUrl;
        setStatus(
          'Le serveur a indiqué un autre domaine API : relance « Connecter » pour l’autoriser.',
          'error',
        );
        return;
      }

      await removePreviousApiHostPermission(previousSettings?.apiUrl || null, normalized.value.apiUrl);

      await saveSettings(normalized.value);
      applySettingsToForm(normalized.value);
      pairingCodeInput.value = '';
      setStatus('Appairage réussi: configuration récupérée et sauvegardée.', 'success');
      await refreshPermissionState();
    } catch (error) {
      setStatus(error instanceof Error ? error.message : 'Échec appairage.', 'error');
    } finally {
      withBusyState(false);
    }
  })();
});

manualForm.addEventListener('submit', (event) => {
  event.preventDefault();

  void (async () => {
    clearStatus();
    withBusyState(true, 'save');

    try {
      const normalized = normalizeSettingsInput(collectSettingsFromForm());

      if (!normalized.ok) {
        setStatus(normalized.message, 'error');
        return;
      }

      const permissionTransition = await ensureApiPermissionTransition(normalized.value.apiUrl);

      if (!permissionTransition.granted) {
        setStatus('Autorisation du domaine API refusée.', 'error');
        return;
      }

      await saveSettings(normalized.value);
      setStatus('Configuration sauvegardée.', 'success');
      await refreshPermissionState();
    } catch (error) {
      setStatus(error instanceof Error ? error.message : 'Erreur de sauvegarde.', 'error');
    } finally {
      withBusyState(false);
    }
  })();
});

testButton.addEventListener('click', () => {
  void (async () => {
    clearStatus();
    withBusyState(true, 'test');
    let testedToken = '';

    try {
      const normalized = normalizeSettingsInput(collectSettingsFromForm());

      if (!normalized.ok) {
        setStatus(normalized.message, 'error');
        return;
      }

      testedToken = normalized.value.ingestToken;
      const permissionGranted = await requestApiHostPermission(normalized.value.apiUrl);

      if (!permissionGranted) {
        setStatus('Permission réseau refusée pour ce domaine API.', 'error');
        return;
      }

      const response = await fetch(`${normalized.value.apiUrl}/ingest`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          Authorization: `Bearer ${normalized.value.ingestToken}`,
        },
        body: JSON.stringify({}),
      });

      const body = (await response.json().catch(() => null)) as
        | {
            error?: string;
          }
        | null;

      if (response.status === 400 && body?.error === 'invalid_payload') {
        setStatus('Configuration valide: serveur joignable, token accepté, endpoint /ingest actif.', 'success');
        return;
      }

      if (response.status === 401 || body?.error === 'unauthorized') {
        setStatus('Token ingest invalide (401 unauthorized).', 'error');
        return;
      }

      if (response.status === 503 || body?.error === 'ingest_api_disabled') {
        setStatus('Le serveur répond mais /ingest est désactivé (503).', 'warning');
        return;
      }

      setStatus(`Serveur joignable, réponse inattendue (${response.status}).`, 'warning');
      await refreshPermissionState();
    } catch (error) {
      // Une erreur fetch peut contenir l'URL et le header Bearer : masquer le jeton.
      setStatus(
        redactSecrets(
          error instanceof Error ? error.message : 'Échec du test réseau.',
          [testedToken],
        ),
        'error',
      );
    } finally {
      withBusyState(false);
    }
  })();
});

apiUrlInput.addEventListener('input', () => {
  void refreshPermissionState();
});

// Thème : la préférence est partagée par le popup et les widgets injectés, le
// sélecteur ne fait que la refléter puis l'enregistrer.
const syncThemeControl = async (): Promise<void> => {
  if (!themeSelect) {
    return;
  }

  themeSelect.value = await readThemePreference();
};

themeSelect?.addEventListener('change', () => {
  const preference = normalizeThemePreference(themeSelect.value);
  void saveThemePreference(preference);
  void applyThemePreference(preference);
});

void initTheme();
void syncThemeControl();
void loadExistingSettings();
