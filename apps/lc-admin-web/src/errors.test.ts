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
});
