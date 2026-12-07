// Name of a board item: its title, or the host of its link for an untitled
// media. The board cards and the soundboard name a media the same way.

export function itemTitle(item) {
  if (item.title) {
    return item.title;
  }
  try {
    const host = new URL(item.media.sourceUrl).hostname.replace(/^www\./, '');
    if (host) {
      return host;
    }
  } catch {
    // Not a link: no host to show.
  }
  return 'Sans titre';
}
