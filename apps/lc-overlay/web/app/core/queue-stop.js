// Request of « Arrêter pour la guilde ». Pure, so it is tested without a DOM.

/**
 * Payload of `media_board_stop`: the guild and the media the board shows as
 * playing, or `null` when there is nothing to stop.
 *
 * The stop names its media so the server stops that one only. A board that is
 * one media late then stops nothing for the overlays already on the next one.
 *
 * @param {string | null | undefined} guildId
 * @param {{ id?: string } | null | undefined} playing
 * @returns {{ guildId: string, jobId: string } | null}
 */
export function stopRequest(guildId, playing) {
  const jobId = playing && typeof playing.id === 'string' ? playing.id.trim() : '';
  if (typeof guildId !== 'string' || guildId === '' || jobId === '') {
    return null;
  }
  return { guildId, jobId };
}

/**
 * Asks the shell to stop, for the whole guild, the media the board shows as
 * playing. Resolves to the shell's answer, or to `null` when nothing is
 * playing: the shell is then asked nothing.
 *
 * @param {string | null | undefined} guildId
 * @param {{ id?: string } | null | undefined} playing
 * @param {(command: string, args: object) => Promise<unknown>} invoke
 */
export async function requestGuildStop(guildId, playing, invoke) {
  const request = stopRequest(guildId, playing);
  if (!request) {
    return null;
  }
  return invoke('media_board_stop', { payload: request });
}
