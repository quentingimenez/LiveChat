import { describe, expect, it } from 'vitest';
import type { RightsResponse } from './api/types';
import {
  changedCells,
  changedCellKeys,
  cloneRights,
  effectivePermissions,
  enforcement,
  findAction,
  resetRightsToDefaults,
  rightsDirty,
  rightsPayload,
  setRightAllowed,
  SURFACE_INTROS,
} from './rights';
import { rightsFixture } from './test-fixtures';

describe('rights matrix', () => {
  it('marks a changed editable cell as dirty', () => {
    const draft = setRightAllowed(rightsFixture, 'overlay', 'viewQueue', 'guest', true);

    expect(rightsDirty(rightsFixture, draft)).toBe(true);
    expect(changedCells(rightsFixture, draft)).toEqual([
      { surface: 'overlay', action: 'viewQueue', role: 'guest', allowed: true },
    ]);
    expect(changedCellKeys(rightsFixture, draft)).toEqual(new Set(['overlay|viewQueue|guest']));
    // The saved copy is untouched.
    expect(findAction(rightsFixture, 'overlay', 'viewQueue')?.cells.guest.allowed).toBe(false);
  });

  it('never changes a fixed cell', () => {
    const draft = setRightAllowed(rightsFixture, 'overlay', 'receiveMedia', 'guest', false);

    expect(findAction(draft, 'overlay', 'receiveMedia')?.cells.guest.allowed).toBe(true);
    expect(rightsDirty(rightsFixture, draft)).toBe(false);
    expect(changedCells(rightsFixture, draft)).toEqual([]);
  });

  it('returns to clean after cancelling or toggling back', () => {
    const changed = setRightAllowed(rightsFixture, 'extension', 'send', 'guest', true);
    expect(rightsDirty(rightsFixture, changed)).toBe(true);

    const cancelled = cloneRights(rightsFixture);
    expect(rightsDirty(rightsFixture, cancelled)).toBe(false);

    const toggledBack = setRightAllowed(changed, 'extension', 'send', 'guest', false);
    expect(rightsDirty(rightsFixture, toggledBack)).toBe(false);
  });

  it('builds the PUT payload, including the Discord admin flag', () => {
    const draft = setRightAllowed(rightsFixture, 'overlay', 'viewQueue', 'guest', true);
    draft.discordAdminIsAdmin = false;

    expect(rightsPayload(rightsFixture, draft)).toEqual({
      cells: [{ surface: 'overlay', action: 'viewQueue', role: 'guest', allowed: true }],
      discordAdminIsAdmin: false,
    });
  });

  it('resets editable cells to their defaults', () => {
    const draft = setRightAllowed(rightsFixture, 'overlay', 'viewQueue', 'member', false);
    const defaults = resetRightsToDefaults(draft);

    expect(findAction(defaults, 'overlay', 'viewQueue')?.cells.member.allowed).toBe(true);
    expect(findAction(defaults, 'overlay', 'receiveMedia')?.cells.guest.allowed).toBe(true);
    expect(rightsDirty(rightsFixture, defaults)).toBe(false);
  });

  it('restores the Discord admin switch default along with the cells', () => {
    const saved: RightsResponse = { ...rightsFixture, discordAdminIsAdmin: false };
    const draft = setRightAllowed(cloneRights(saved), 'overlay', 'viewQueue', 'guest', true);

    const defaults = resetRightsToDefaults(draft);

    // A missing server_flags row means true (migration 0012, contract § 5):
    // « Valeurs par défaut » has to restore the switch too, otherwise the
    // operator can neither see nor save the default again.
    expect(defaults.discordAdminIsAdmin).toBe(true);
    expect(rightsDirty(saved, defaults)).toBe(true);
    expect(rightsPayload(saved, defaults)).toEqual({ cells: [], discordAdminIsAdmin: true });
  });

  it('computes effective permissions for a read-only guest session', () => {
    const memberPermissions = effectivePermissions(rightsFixture, 'member', 'normal', false);
    expect(memberPermissions.find((permission) => permission.action === 'viewQueue')?.granted).toBe(
      true,
    );
    expect(memberPermissions.find((permission) => permission.action === 'viewBoard')?.granted).toBe(
      true,
    );

    const readOnly = effectivePermissions(rightsFixture, 'admin', 'invite_read_only', false);
    expect(readOnly.find((permission) => permission.action === 'viewQueue')?.granted).toBe(false);
    expect(readOnly.find((permission) => permission.action === 'receiveMedia')?.granted).toBe(true);
  });

  it('honours the guild flag for guests viewing the board', () => {
    const withoutFlag = effectivePermissions(rightsFixture, 'guest', 'normal', false);
    expect(withoutFlag.find((permission) => permission.action === 'viewBoard')?.granted).toBe(false);

    const withFlag = effectivePermissions(rightsFixture, 'guest', 'normal', true);
    expect(withFlag.find((permission) => permission.action === 'viewBoard')?.granted).toBe(true);
  });

  it('derives the documented enforcement column', () => {
    expect(enforcement('overlay', 'viewQueue')).toEqual({
      label: 'Vérifié par le serveur',
      className: 'is-ok',
    });
    expect(enforcement('extension', 'pair').className).toBe('is-ok');
    // POST /ingest re-reads the author member's role at every send: the console
    // must not warn that rights are only checked when pairing (contract § 5).
    expect(enforcement('extension', 'send')).toEqual({
      label: 'Vérifié à chaque envoi',
      className: 'is-ok',
    });
  });

  it('does not claim extension rights are only checked when pairing', () => {
    expect(SURFACE_INTROS.extension).not.toMatch(/vérifié qu.à l.appairage/);
  });
});
