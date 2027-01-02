import { fireEvent, render, screen, waitFor } from '@testing-library/preact';
import { describe, expect, it, vi } from 'vitest';
import { LoginScreen } from './LoginScreen';

const HERE = `${window.location.origin}/admin/auth/discord`;
const ELSEWHERE = 'https://panel.example/admin/auth/discord';

describe('LoginScreen', () => {
  it('renders both login methods and the OAuth error message', () => {
    render(
      <LoginScreen
        methods={{ discord: true, discordUrl: HERE, secret: true }}
        errorCode="not_allowed"
        onSubmitSecret={vi.fn()}
      />,
    );

    const discord = screen.getByRole('link', { name: /Se connecter avec Discord/ });
    expect(discord.getAttribute('href')).toBe(HERE);
    // Discord comes back to this very address: nothing to announce.
    expect(screen.queryByText(/Discord ouvre la console/)).toBeNull();
    expect(screen.getByLabelText(/Secret d’administration/)).toBeTruthy();
    expect(screen.getByText(/n’est pas autorisé/)).toBeTruthy();
    expect(screen.getByRole('button', { name: /Se connecter avec le secret/ })).toBeTruthy();
  });

  it('hides the Discord link when only the secret method is available', () => {
    render(
      <LoginScreen methods={{ discord: false, discordUrl: null, secret: true }} onSubmitSecret={vi.fn()} />,
    );

    expect(screen.queryByRole('link', { name: /Se connecter avec Discord/ })).toBeNull();
    expect(screen.getByLabelText(/Secret d’administration/)).toBeTruthy();
    // The intro does not promise a Discord login that is not offered.
    expect(screen.queryByText(/compte Discord/)).toBeNull();
    expect(screen.getByText(/avec le secret d’administration de ce serveur/)).toBeTruthy();
  });

  it('shows a readable state when no method is available', () => {
    render(
      <LoginScreen methods={{ discord: false, discordUrl: null, secret: false }} onSubmitSecret={vi.fn()} />,
    );

    expect(screen.getByText(/Aucune méthode de connexion/)).toBeTruthy();
  });

  it('submits the secret through the callback', async () => {
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(<LoginScreen methods={{ discord: false, discordUrl: null, secret: true }} onSubmitSecret={onSubmit} />);

    fireEvent.input(screen.getByLabelText(/Secret d’administration/), {
      target: { value: 's3cret' },
    });
    fireEvent.click(screen.getByRole('button', { name: /Se connecter avec le secret/ }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledWith('s3cret'));
  });

  it('starts the Discord login on the public address and says so beforehand', () => {
    render(
      <LoginScreen
        methods={{ discord: true, discordUrl: ELSEWHERE, secret: true }}
        onSubmitSecret={vi.fn()}
      />,
    );

    const discord = screen.getByRole('link', { name: /Se connecter avec Discord/ });
    expect(discord.getAttribute('href')).toBe(ELSEWHERE);
    const note = screen.getByText(/Discord ouvre la console sur/);
    expect(note.textContent).toContain('panel.example');
    expect(note.textContent).toContain(`rester sur ${window.location.host}`);
    expect(discord.getAttribute('aria-describedby')).toBe(note.id);
  });

  it('tells the two addresses apart when only the scheme differs', () => {
    render(
      <LoginScreen
        methods={{
          discord: true,
          discordUrl: `https://${window.location.host}/admin/auth/discord`,
          secret: true,
        }}
        onSubmitSecret={vi.fn()}
      />,
    );

    expect(screen.getByText(/Discord ouvre la console sur/).textContent).toBe(
      `Discord ouvre la console sur https://${window.location.host}. Pour rester sur ${window.location.origin}, utilise le secret.`,
    );
  });

  it('does not suggest the secret when it is disabled', () => {
    render(
      <LoginScreen
        methods={{ discord: true, discordUrl: ELSEWHERE, secret: false }}
        onSubmitSecret={vi.fn()}
      />,
    );

    const note = screen.getByText(/Discord ouvre la console sur/);
    expect(note.textContent).toContain('panel.example');
    expect(note.textContent).not.toMatch(/secret|rester/);
  });

  it.each([null, 'not a url'])('falls back to the current address for %s', (discordUrl) => {
    render(
      <LoginScreen
        methods={{ discord: true, discordUrl, secret: true }}
        onSubmitSecret={vi.fn()}
      />,
    );

    expect(
      screen.getByRole('link', { name: /Se connecter avec Discord/ }).getAttribute('href'),
    ).toBe('/admin/auth/discord');
    expect(screen.queryByText(/Discord ouvre la console/)).toBeNull();
  });
});
