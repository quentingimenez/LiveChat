import { describe, expect, it } from 'vitest';
import { ApiError } from './api/client';
import { describeError } from './errors';

describe('describeError', () => {
  it('explique un cookie source inexploitable avec les formats acceptés', () => {
    const message = describeError(
      new ApiError(400, 'invalid_source_cookie', 'invalid_source_cookie'),
    );
    expect(message).toContain('cookie exploitable');
    expect(message).toContain('DevTools');
    expect(message).toContain('Netscape');
    expect(message).toContain('Cookie-Editor');
  });

  it('garde le message générique pour un code d’erreur inconnu', () => {
    expect(describeError(new ApiError(400, 'code_inconnu', 'code_inconnu'))).toBe(
      'La requête a échoué.',
    );
  });

  it('affiche le secret incorrect plutôt que l’expiration de session sur un 401', () => {
    expect(describeError(new ApiError(401, 'invalid_secret', 'invalid_secret'))).toBe(
      'Secret d’administration incorrect.',
    );
  });

  it('garde le message d’expiration pour un 401 unauthorized', () => {
    expect(describeError(new ApiError(401, 'unauthorized', 'unauthorized'))).toBe(
      'Ta session a expiré. Reconnecte-toi.',
    );
  });

  it('garde le message d’indisponibilité pour un 404, même avec un code connu', () => {
    expect(describeError(new ApiError(404, 'invalid_secret', 'invalid_secret'))).toBe(
      'Indisponible sur ce serveur.',
    );
  });
});
