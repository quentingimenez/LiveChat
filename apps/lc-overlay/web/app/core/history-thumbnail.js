// Tile of a queue history row.
//
// What this module protects: a history row shows the picture of the media it
// played, so two plays are told apart at a glance. The server sends it as
// `thumbnail` (`{url, width, height, version}`): the cover of a video or of an
// audio, or the image itself. Without one — a direct text, a purged media, a
// cover that was never made, an older server — the tile keeps the glyph of the
// media kind instead of an empty frame. Pure module (no DOM, no Tauri access)
// so it stays testable under `node --test`.

import { withVersion } from './detail-drawer.js';

const KIND_ICONS = new Set(['video', 'image', 'audio']);

// `url` is the picture to load (`null`: none), `icon` the glyph shown without
// it, while it loads, and when it fails to load.
export function historyTile(job) {
  const kind = (job && ((job.media && job.media.kind) || job.kind)) || null;
  const icon = KIND_ICONS.has(kind) ? kind : 'play';
  const thumbnail = job && job.thumbnail;
  const url = thumbnail && typeof thumbnail.url === 'string' && thumbnail.url ? withVersion(thumbnail.url, thumbnail.version) : null;
  return { url, icon };
}
