const HTTP_PROTOCOLS = new Set(['http:', 'https:']);
const YOUTUBE_HOSTS = new Set(['www.youtube.com', 'youtube.com', 'm.youtube.com', 'youtu.be']);
const TWITTER_HOSTS = new Set(['x.com', 'www.x.com', 'twitter.com', 'www.twitter.com']);
const TWITCH_HOSTS = new Set(['twitch.tv', 'www.twitch.tv', 'm.twitch.tv']);
const isTikTokHost = (hostname: string): boolean => hostname === 'tiktok.com' || hostname.endsWith('.tiktok.com');

const toUrl = (raw: string, base?: string): URL | null => {
  try {
    return new URL(raw, base);
  } catch {
    return null;
  }
};

const trimAndNormalize = (value: string): string => value.trim();

const normalizeOriginBase = (url: URL): string => {
  const pathWithoutTrailingSlash = url.pathname.replace(/\/+$/, '');
  const path = pathWithoutTrailingSlash === '/' ? '' : pathWithoutTrailingSlash;
  return `${url.origin}${path}${url.search}`;
};

const extractYouTubeTimestamp = (url: URL): string | null => {
  const fromQuery = url.searchParams.get('t') || url.searchParams.get('start');
  if (fromQuery && fromQuery.trim()) {
    return fromQuery.trim();
  }

  const hash = url.hash.replace(/^#/, '').trim();
  if (!hash) {
    return null;
  }

  if (/^\d+$/.test(hash)) {
    return hash;
  }

  const hashParams = new URLSearchParams(hash);
  const fromHash = hashParams.get('t') || hashParams.get('start');
  if (fromHash && fromHash.trim()) {
    return fromHash.trim();
  }

  return null;
};

export const normalizeApiUrl = (rawUrl: string): string => {
  const candidate = trimAndNormalize(rawUrl);
  const parsed = toUrl(candidate);

  if (!parsed || parsed.protocol !== 'https:') {
    throw new Error('URL API invalide. Utilise https://.');
  }

  parsed.hash = '';
  return normalizeOriginBase(parsed);
};

export const toApiOriginPattern = (apiUrl: string): string => {
  const normalized = normalizeApiUrl(apiUrl);
  const parsed = new URL(normalized);
  return `${parsed.origin}/*`;
};

export const normalizeGenericHttpUrl = (rawUrl: string, base?: string): string | null => {
  const parsed = toUrl(rawUrl.trim(), base);

  if (!parsed || !HTTP_PROTOCOLS.has(parsed.protocol)) {
    return null;
  }

  parsed.hash = '';
  return parsed.toString();
};

// Page du direct d'une chaîne, telle que le serveur la reconnaît (`live_page`
// dans crates/lc-media/src/live.rs) : YouTube y affiche la page de lecture sans
// changer d'adresse, donc sans `v=`.
const YOUTUBE_LIVE_PAGE_PATH = /^\/(@[\w.%-]+\/live|(?:channel|c|user)\/[\w.%-]+\/live)\/?$/;
// `/live/<id>` : autre adresse de la page de lecture d'un direct.
const YOUTUBE_LIVE_VIDEO_PATH = /^\/live\/([\w-]+)\/?$/;

export const normalizeYoutubeUrl = (rawUrl: string, base?: string): string | null => {
  const parsed = toUrl(rawUrl.trim(), base);

  if (!parsed || !YOUTUBE_HOSTS.has(parsed.hostname.toLowerCase())) {
    return null;
  }

  const timestamp = extractYouTubeTimestamp(parsed);

  if (parsed.hostname.toLowerCase() === 'youtu.be') {
    const shortId = parsed.pathname.replace(/^\//, '').trim();

    if (!shortId) {
      return null;
    }

    const watchUrl = new URL('https://www.youtube.com/watch');
    watchUrl.searchParams.set('v', shortId);
    if (timestamp) {
      watchUrl.searchParams.set('t', timestamp);
    }
    return watchUrl.toString();
  }

  if (parsed.pathname.startsWith('/shorts/')) {
    const shortId = parsed.pathname.split('/').filter(Boolean)[1];

    if (!shortId) {
      return null;
    }

    const shortsUrl = new URL(`https://www.youtube.com/shorts/${shortId}`);
    if (timestamp) {
      shortsUrl.searchParams.set('t', timestamp);
    }
    return shortsUrl.toString();
  }

  const livePage = parsed.pathname.match(YOUTUBE_LIVE_PAGE_PATH);

  if (livePage) {
    return `https://www.youtube.com/${livePage[1]}`;
  }

  const videoId = parsed.searchParams.get('v') || parsed.pathname.match(YOUTUBE_LIVE_VIDEO_PATH)?.[1];

  if (!videoId) {
    return null;
  }

  const watchUrl = new URL('https://www.youtube.com/watch');
  watchUrl.searchParams.set('v', videoId);

  if (timestamp) {
    watchUrl.searchParams.set('t', timestamp);
  }

  return watchUrl.toString();
};

export const normalizeTikTokVideoUrl = (rawUrl: string, base?: string): string | null => {
  const parsed = toUrl(rawUrl.trim(), base);

  if (!parsed || !isTikTokHost(parsed.hostname.toLowerCase())) {
    return null;
  }

  const namedMediaMatch = parsed.pathname.match(/^\/@([^/]+)\/(video|photo)\/(\d{15,22})(?:\/|$)/i);
  if (namedMediaMatch) {
    return `https://www.tiktok.com/@${namedMediaMatch[1]}/${namedMediaMatch[2].toLowerCase()}/${namedMediaMatch[3]}`;
  }

  const genericMediaMatch = parsed.pathname.match(/^\/(video|photo)\/(\d{15,22})(?:\/|$)/i);
  if (genericMediaMatch) {
    return `https://www.tiktok.com/${genericMediaMatch[1].toLowerCase()}/${genericMediaMatch[2]}`;
  }

  return null;
};

// Nom de compte tel que le serveur l'accepte pour un LIVE (`is_tiktok_user_name`
// dans crates/lc-media/src/live.rs) : 1 à 24 lettres, chiffres, `_` ou `.`.
const TIKTOK_LIVE_PATH = /^\/@([a-z0-9_.]{1,24})\/live\/?$/i;

/** Page d'un LIVE TikTok (`/@compte/live`), sans requête ni fragment. */
export const normalizeTikTokLiveUrl = (rawUrl: string, base?: string): string | null => {
  const parsed = toUrl(rawUrl, base);

  if (!parsed || !isTikTokHost(parsed.hostname.toLowerCase())) {
    return null;
  }

  const liveMatch = parsed.pathname.match(TIKTOK_LIVE_PATH);
  return liveMatch ? `https://www.tiktok.com/@${liveMatch[1].toLowerCase()}/live` : null;
};

/** Ce qu'un bouton TikTok peut envoyer : une vidéo, un carrousel ou un LIVE. */
export const normalizeTikTokTargetUrl = (rawUrl: string, base?: string): string | null =>
  normalizeTikTokVideoUrl(rawUrl, base) ?? normalizeTikTokLiveUrl(rawUrl, base);

// Premiers segments de twitch.tv qui sont des pages du site, pas des chaînes.
// Même liste que `TWITCH_RESERVED_PATHS` du serveur (crates/lc-media/src/live.rs),
// sauf `p` : trop court pour un nom de chaîne, il est déjà refusé.
const TWITCH_RESERVED_PATHS = new Set([
  'bits',
  'broadcast',
  'collections',
  'creatorcamp',
  'directory',
  'downloads',
  'drops',
  'embed',
  'event',
  'friends',
  'following',
  'inventory',
  'jobs',
  'login',
  'messages',
  'moderator',
  'popout',
  'prime',
  'privacy',
  'products',
  'search',
  'settings',
  'signup',
  'store',
  'subscriptions',
  'team',
  'turbo',
  'videos',
  'wallet',
]);
// Identifiant Twitch : 3 à 25 lettres, chiffres ou `_`.
const TWITCH_CHANNEL_PATH = /^\/([a-z0-9_]{3,25})\/?$/i;

/** Page d'une chaîne Twitch (`twitch.tv/<chaîne>`), là où se regarde son direct. */
export const normalizeTwitchChannelUrl = (rawUrl: string, base?: string): string | null => {
  const parsed = toUrl(rawUrl, base);

  if (!parsed || parsed.protocol !== 'https:' || !TWITCH_HOSTS.has(parsed.hostname.toLowerCase())) {
    return null;
  }

  const channel = parsed.pathname.match(TWITCH_CHANNEL_PATH)?.[1].toLowerCase();
  return channel && !TWITCH_RESERVED_PATHS.has(channel) ? `https://www.twitch.tv/${channel}` : null;
};

export const normalizeTwitterStatusUrl = (rawUrl: string, base?: string): string | null => {
  const parsed = toUrl(rawUrl.trim(), base);

  if (
    !parsed ||
    !TWITTER_HOSTS.has(parsed.hostname.toLowerCase()) ||
    parsed.protocol !== 'https:' ||
    parsed.username ||
    parsed.password ||
    (parsed.port !== '' && parsed.port !== '443')
  ) {
    return null;
  }

  const userStatusMatch = parsed.pathname.match(/^\/([^/]+)\/status\/(\d+)(?:\/|$)/i);
  if (userStatusMatch) {
    return `https://x.com/${userStatusMatch[1]}/status/${userStatusMatch[2]}`;
  }

  const webStatusMatch = parsed.pathname.match(/^\/i\/web\/status\/(\d+)(?:\/|$)/i);
  if (webStatusMatch) {
    return `https://x.com/i/web/status/${webStatusMatch[1]}`;
  }

  return null;
};

export const isIngestTargetAllowedForSource = (source: string | undefined, rawUrl: string): boolean => {
  switch (source) {
    case 'youtube':
      return normalizeYoutubeUrl(rawUrl) !== null;
    case 'tiktok':
      return normalizeTikTokTargetUrl(rawUrl) !== null;
    case 'twitter':
      return normalizeTwitterStatusUrl(rawUrl) !== null;
    case 'twitch':
      return normalizeTwitchChannelUrl(rawUrl) !== null;
    default:
      // Menu contextuel et popup : l'URL saisie reste générique.
      return true;
  }
};

export const resolveIngestTargetUrl = (rawUrl: string, base?: string): string | null => {
  const candidate = trimAndNormalize(rawUrl);

  if (!candidate) {
    return null;
  }

  const parsed = toUrl(candidate, base);
  if (!parsed) {
    return null;
  }

  const hostname = parsed.hostname.toLowerCase();

  if (YOUTUBE_HOSTS.has(hostname)) {
    return normalizeYoutubeUrl(parsed.toString(), base);
  }

  if (isTikTokHost(hostname)) {
    return normalizeTikTokTargetUrl(parsed.toString(), base) || normalizeGenericHttpUrl(parsed.toString());
  }

  if (TWITTER_HOSTS.has(hostname)) {
    return normalizeTwitterStatusUrl(parsed.toString(), base);
  }

  return normalizeTwitchChannelUrl(parsed.toString(), base) || normalizeGenericHttpUrl(parsed.toString());
};

interface ContextUrlCandidates {
  linkUrl?: string;
  srcUrl?: string;
  pageUrl?: string;
  tabUrl?: string;
}

export const resolveUrlFromContextCandidates = (candidates: ContextUrlCandidates): string | null => {
  const orderedCandidates = [candidates.linkUrl, candidates.srcUrl, candidates.pageUrl, candidates.tabUrl].filter(
    (value): value is string => typeof value === 'string' && value.trim().length > 0,
  );

  for (const candidate of orderedCandidates) {
    const normalized = resolveIngestTargetUrl(candidate);
    if (normalized) {
      return normalized;
    }
  }

  return null;
};
