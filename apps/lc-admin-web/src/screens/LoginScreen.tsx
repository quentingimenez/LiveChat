import { useEffect, useState } from 'preact/hooks';
import { DISCORD_LOGIN_URL } from '../api/client';
import type { AuthMethods } from '../api/types';
import { Icon } from '../components/icons';
import { describeError, loginErrorMessage } from '../errors';

export interface LoginScreenProps {
  methods: AuthMethods | null;
  errorCode?: string;
  serverError?: string | null;
  onSubmitSecret: (secret: string) => Promise<void>;
}

/**
 * Where the Discord login starts, and both addresses by name when that is not
 * the one in use. Discord only returns to the server's public address: a login
 * started elsewhere (LAN, VPN) would come back without its `state` cookie.
 */
function discordTarget(url: string | null | undefined): {
  href: string;
  move: { to: string; from: string } | null;
} {
  const here = window.location;
  let target: URL;
  try {
    target = new URL(url ?? '');
  } catch {
    return { href: DISCORD_LOGIN_URL, move: null };
  }
  if (target.origin === here.origin) {
    return { href: target.href, move: null };
  }
  // The host alone would name both addresses when only the scheme differs.
  const part = target.host === here.host ? 'origin' : 'host';
  return { href: target.href, move: { to: target[part], from: here[part] } };
}

export function LoginScreen({ methods, errorCode, serverError, onSubmitSecret }: LoginScreenProps) {
  const [secret, setSecret] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);

  useEffect(() => {
    document.title = 'Connexion — LiveChat Administration';
  }, []);

  const discordAvailable = methods?.discord === true;
  const secretAvailable = methods?.secret === true;
  const methodsKnown = methods !== null;
  const noMethod = methodsKnown && !discordAvailable && !secretAvailable;
  const discord = discordTarget(methods?.discordUrl);
  const queryError = loginErrorMessage(errorCode);

  const submit = async (event: Event) => {
    event.preventDefault();
    if (submitting) {
      return;
    }
    setFormError(null);
    setSubmitting(true);
    try {
      await onSubmitSecret(secret);
    } catch (error) {
      setFormError(describeError(error));
    } finally {
      setSubmitting(false);
    }
  };

  const host = typeof window !== 'undefined' ? window.location.host : 'livechat';

  return (
    <div class="login">
      <section class="login-aside">
        <div class="brand">
          <svg aria-hidden="true" focusable="false">
            <use href="#i-logo" />
          </svg>
          <span>
            LiveChat
            <small>Administration du serveur</small>
          </span>
        </div>
        <div>
          <h1>La régie du serveur.</h1>
          <p class="lede">
            Guildes, overlays, accès, médias et réglages de toute l’instance. Réservé aux
            administrateurs du serveur LiveChat.
          </p>
        </div>
        <dl class="login-facts">
          <div>
            <dt>Instance</dt>
            <dd>{host}</dd>
          </div>
          <div>
            <dt>Version</dt>
            <dd>console</dd>
          </div>
          <div>
            <dt>État</dt>
            <dd>{serverError ? 'hors ligne' : 'opérationnel'}</dd>
          </div>
        </dl>
      </section>
      <main class="login-main" id="content">
        <div class="login-box">
          <h2>Connexion</h2>
          {discordAvailable ? (
            <p>Connecte-toi avec le compte Discord déclaré comme administrateur de ce serveur.</p>
          ) : secretAvailable ? (
            <p>Connecte-toi avec le secret d’administration de ce serveur.</p>
          ) : null}

          {queryError ? (
            <div class="login-error" role="alert">
              <Icon name="alert" />
              <span>{queryError}</span>
            </div>
          ) : null}
          {serverError ? (
            <div class="login-error" role="alert">
              <Icon name="alert" />
              <span>{serverError}</span>
            </div>
          ) : null}

          {methodsKnown && discordAvailable ? (
            <a
              class="btn-discord"
              href={discord.href}
              aria-describedby={discord.move ? 'discord-target' : undefined}
            >
              <Icon name="discord" />
              Se connecter avec Discord
            </a>
          ) : null}
          {methodsKnown && discordAvailable && discord.move ? (
            <p class="hint" id="discord-target">
              Discord ouvre la console sur {discord.move.to}.
              {secretAvailable ? ` Pour rester sur ${discord.move.from}, utilise le secret.` : null}
            </p>
          ) : null}

          {methodsKnown && discordAvailable && secretAvailable ? <div class="or">ou</div> : null}

          {methodsKnown && secretAvailable ? (
            <form onSubmit={submit}>
              <label for="secret">Secret d’administration</label>
              <input
                class="field is-after-label"
                id="secret"
                type="password"
                autocomplete="current-password"
                placeholder="ADMIN_UI_TOKEN"
                value={secret}
                onInput={(event) => setSecret(event.currentTarget.value)}
              />
              <p class="hint">
                Accès de secours, sans Discord : la valeur de <span class="mono">ADMIN_UI_TOKEN</span> du
                serveur.
              </p>
              <button class="btn is-block" type="submit" disabled={submitting || !secret}>
                {submitting ? 'Connexion…' : 'Se connecter avec le secret'}
              </button>
            </form>
          ) : null}

          {formError ? (
            <div class="login-error" role="alert">
              <Icon name="alert" />
              <span>{formError}</span>
            </div>
          ) : null}

          {noMethod ? (
            <p class="login-note is-err">
              <Icon name="info" />
              <span>
                Aucune méthode de connexion n’est disponible sur ce serveur. La console peut être
                désactivée ou ses accès pas encore configurés.
              </span>
            </p>
          ) : null}

          {!methodsKnown && !serverError ? (
            <p class="login-note">
              <Icon name="info" />
              <span>Vérification des méthodes de connexion…</span>
            </p>
          ) : null}

          <p class="login-note">
            <Icon name="shield" />
            <span>
              Session de 7 jours dans un cookie <span class="mono">HttpOnly</span>. Le secret n’est
              jamais stocké dans le navigateur ni placé dans une URL.
            </span>
          </p>
        </div>
      </main>
    </div>
  );
}
