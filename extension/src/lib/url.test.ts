import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import {
  isIngestTargetAllowedForSource,
  normalizeApiUrl,
  normalizeTikTokLiveUrl,
  normalizeTikTokTargetUrl,
  normalizeTikTokVideoUrl,
  normalizeTwitchChannelUrl,
  normalizeTwitterStatusUrl,
  normalizeYoutubeUrl,
  resolveIngestTargetUrl,
  resolveUrlFromContextCandidates,
  toApiOriginPattern,
} from './url';

describe('url helpers', () => {
  it('normalise une URL API en retirant le slash final', () => {
    expect(normalizeApiUrl('https://livechat.exemple.com/')).toBe('https://livechat.exemple.com');
  });

  it('accepte https avec espace, casse et port en conservant le chemin', () => {
    expect(normalizeApiUrl('  HTTPS://LiveChat.Exemple.com:8443/api/  ')).toBe(
      'https://livechat.exemple.com:8443/api',
    );
  });

  it('refuse une URL API http', () => {
    expect(() => normalizeApiUrl('http://livechat.exemple.com')).toThrow(
      'URL API invalide. Utilise https://.',
    );
    expect(() => normalizeApiUrl('http://livechat.exemple.com:8080/api')).toThrow(
      'URL API invalide. Utilise https://.',
    );
    expect(() => toApiOriginPattern('http://livechat.exemple.com')).toThrow(
      'URL API invalide. Utilise https://.',
    );
  });

  it('refuse http même sur la boucle locale', () => {
    expect(() => normalizeApiUrl('http://localhost:3000/')).toThrow(
      'URL API invalide. Utilise https://.',
    );
    expect(() => normalizeApiUrl('http://127.0.0.1:3000')).toThrow(
      'URL API invalide. Utilise https://.',
    );
    expect(() => normalizeApiUrl('http://[::1]:3000')).toThrow(
      'URL API invalide. Utilise https://.',
    );
  });

  it('refuse une URL http quel que soit l’hôte', () => {
    expect(() => normalizeApiUrl('http://localhost.exemple.com')).toThrow(
      'URL API invalide. Utilise https://.',
    );
    expect(() => normalizeApiUrl('http://localhost.evil.com:3000')).toThrow(
      'URL API invalide. Utilise https://.',
    );
    expect(() => normalizeApiUrl('http://127.0.0.1.evil.com')).toThrow(
      'URL API invalide. Utilise https://.',
    );
  });

  it('refuse une URL API malformée ou de schéma non http', () => {
    expect(() => normalizeApiUrl('')).toThrow();
    expect(() => normalizeApiUrl('livechat.exemple.com')).toThrow();
    expect(() => normalizeApiUrl('ftp://livechat.exemple.com')).toThrow();
    expect(() => normalizeApiUrl('javascript:alert(1)')).toThrow();
  });

  it('calcule un pattern d’origine pour permissions', () => {
    expect(toApiOriginPattern('https://livechat.exemple.com/api')).toBe('https://livechat.exemple.com/*');
  });

  it('normalise une URL YouTube watch', () => {
    expect(normalizeYoutubeUrl('https://m.youtube.com/watch?v=abc123&t=20')).toBe(
      'https://www.youtube.com/watch?v=abc123&t=20',
    );
  });

  it('normalise une URL YouTube youtu.be en conservant le timestamp', () => {
    expect(normalizeYoutubeUrl('https://youtu.be/abc123?si=test&t=108')).toBe(
      'https://www.youtube.com/watch?v=abc123&t=108',
    );
  });

  it('normalise une URL YouTube watch avec start', () => {
    expect(normalizeYoutubeUrl('https://www.youtube.com/watch?v=abc123&start=42')).toBe(
      'https://www.youtube.com/watch?v=abc123&t=42',
    );
  });

  it('normalise une URL YouTube shorts', () => {
    expect(normalizeYoutubeUrl('https://www.youtube.com/shorts/XYZ987?feature=share')).toBe(
      'https://www.youtube.com/shorts/XYZ987',
    );
  });

  it('ramène la page /live/<id> d’un direct YouTube à sa vidéo', () => {
    expect(normalizeYoutubeUrl('https://www.youtube.com/live/4t4AQ15yj1M?si=abc')).toBe(
      'https://www.youtube.com/watch?v=4t4AQ15yj1M',
    );
    expect(normalizeYoutubeUrl('https://www.youtube.com/live/4t4AQ15yj1M?t=90')).toBe(
      'https://www.youtube.com/watch?v=4t4AQ15yj1M&t=90',
    );
    expect(normalizeYoutubeUrl('https://www.youtube.com/live')).toBeNull();
    expect(normalizeYoutubeUrl('https://www.youtube.com/live/')).toBeNull();
    expect(normalizeYoutubeUrl('https://www.youtube.com/live/4t4AQ15yj1M/chat')).toBeNull();
    expect(normalizeYoutubeUrl('https://www.youtube.com/feed/live/4t4AQ15yj1M')).toBeNull();
  });

  it('garde la page du direct d’une chaîne YouTube, sous la forme que le serveur reconnaît', () => {
    expect(normalizeYoutubeUrl('https://youtube.com/@LofiGirl/live?si=abc#x')).toBe(
      'https://www.youtube.com/@LofiGirl/live',
    );
    expect(normalizeYoutubeUrl('https://m.youtube.com/@LofiGirl/live/')).toBe(
      'https://www.youtube.com/@LofiGirl/live',
    );
    expect(normalizeYoutubeUrl('https://www.youtube.com/channel/UCSJ4gkVC6NrvII8umztf0Ow/live')).toBe(
      'https://www.youtube.com/channel/UCSJ4gkVC6NrvII8umztf0Ow/live',
    );
    expect(normalizeYoutubeUrl('https://www.youtube.com/c/LofiGirl/live')).toBe('https://www.youtube.com/c/LofiGirl/live');
    expect(normalizeYoutubeUrl('https://www.youtube.com/user/lofi_girl/live')).toBe(
      'https://www.youtube.com/user/lofi_girl/live',
    );
  });

  it('refuse une page de chaîne YouTube qui n’est pas celle de son direct', () => {
    for (const url of [
      'https://www.youtube.com/@LofiGirl',
      'https://www.youtube.com/@LofiGirl/videos',
      'https://www.youtube.com/@LofiGirl/live/extra',
      'https://www.youtube.com/feed/@LofiGirl/live',
      'https://www.youtube.com/feed/channel/UCSJ4gkVC6NrvII8umztf0Ow/live',
      'https://www.youtube.com/@/live',
      'https://www.youtube.com/channel//live',
      'https://www.youtube.com/playlist/abc/live',
      'https://www.youtube.com/@bad!handle/live',
      'https://www.youtube.com/c/a+b/live',
    ]) {
      expect(normalizeYoutubeUrl(url), url).toBeNull();
    }
  });

  it('normalise la page d’une chaîne Twitch', () => {
    expect(normalizeTwitchChannelUrl('https://www.twitch.tv/Idreau_?referrer=raid#x')).toBe(
      'https://www.twitch.tv/idreau_',
    );
    expect(normalizeTwitchChannelUrl('https://twitch.tv/abc/')).toBe('https://www.twitch.tv/abc');
    expect(normalizeTwitchChannelUrl('https://m.twitch.tv/abcdefghijklmnopqrstuvwxy')).toBe(
      'https://www.twitch.tv/abcdefghijklmnopqrstuvwxy',
    );
    expect(normalizeTwitchChannelUrl('/idreau_', 'https://www.twitch.tv/directory')).toBe(
      'https://www.twitch.tv/idreau_',
    );
  });

  it('refuse ce qui n’est pas la page d’une chaîne Twitch', () => {
    for (const url of [
      'https://www.twitch.tv/',
      'https://www.twitch.tv/directory',
      'https://www.twitch.tv/videos',
      'https://www.twitch.tv/Settings',
      'https://www.twitch.tv/idreau_/videos',
      'https://www.twitch.tv/idreau_/clip/Abc',
      'https://www.twitch.tv/ab',
      'https://www.twitch.tv/abcdefghijklmnopqrstuvwxyz',
      'https://www.twitch.tv/bad-name',
      'https://clips.twitch.tv/idreau_',
      'https://eviltwitch.tv/idreau_',
      'http://www.twitch.tv/idreau_',
    ]) {
      expect(normalizeTwitchChannelUrl(url), url).toBeNull();
    }
  });

  it('refuse chaque page du site que le serveur ne prend pas pour une chaîne Twitch', () => {
    // Contrat avec le serveur : la liste est lue dans son code, pas recopiée ici.
    const serverSource = readFileSync(
      resolve(dirname(fileURLToPath(import.meta.url)), '../../../crates/lc-media/src/live.rs'),
      'utf8',
    );
    const list = /const TWITCH_RESERVED_PATHS: &\[&str\] = &\[([^\]]*)\]/.exec(serverSource);
    const reserved = [...(list?.[1] ?? '').matchAll(/"([a-z0-9_]+)"/g)].map((match) => match[1]);

    expect(reserved.length, 'liste TWITCH_RESERVED_PATHS introuvable dans live.rs').toBeGreaterThan(20);
    for (const path of reserved) {
      expect(normalizeTwitchChannelUrl(`https://www.twitch.tv/${path}`), path).toBeNull();
    }
  });

  it('applique à Twitch la règle des cibles par plateforme', () => {
    expect(isIngestTargetAllowedForSource('twitch', 'https://www.twitch.tv/idreau_')).toBe(true);
    expect(isIngestTargetAllowedForSource('twitch', 'https://www.twitch.tv/directory')).toBe(false);
    expect(isIngestTargetAllowedForSource('twitch', 'https://www.youtube.com/watch?v=abc123')).toBe(false);
    expect(isIngestTargetAllowedForSource('youtube', 'https://www.youtube.com/@LofiGirl/live')).toBe(true);
  });

  it('envoie la forme canonique d’une chaîne Twitch et laisse passer ses autres pages', () => {
    expect(resolveIngestTargetUrl('https://twitch.tv/Idreau_?referrer=raid')).toBe('https://www.twitch.tv/idreau_');
    expect(resolveIngestTargetUrl('https://www.twitch.tv/videos/123456')).toBe('https://www.twitch.tv/videos/123456');
  });

  it('normalise une URL TikTok vidéo', () => {
    expect(normalizeTikTokVideoUrl('https://www.tiktok.com/@livechat/video/7591173294007651598?foo=bar')).toBe(
      'https://www.tiktok.com/@livechat/video/7591173294007651598',
    );
  });

  it('normalise une URL TikTok photo', () => {
    expect(normalizeTikTokVideoUrl('https://www.tiktok.com/@livechat/photo/7444444444444444444?foo=bar')).toBe(
      'https://www.tiktok.com/@livechat/photo/7444444444444444444',
    );
  });

  it('normalise une URL TikTok générique', () => {
    expect(normalizeTikTokVideoUrl('https://www.tiktok.com/video/7591173294007651598?foo=bar')).toBe(
      'https://www.tiktok.com/video/7591173294007651598',
    );
  });

  it('rejette une URL TikTok avec un id trop court', () => {
    expect(normalizeTikTokVideoUrl('https://www.tiktok.com/video/12345')).toBeNull();
  });

  it('normalise la page d’un LIVE TikTok', () => {
    expect(
      normalizeTikTokLiveUrl('https://www.tiktok.com/@Some.User_1/live?enter_from_merge=homepage_hot&session_position=1#x'),
    ).toBe('https://www.tiktok.com/@some.user_1/live');
    expect(normalizeTikTokLiveUrl('/@deadunstable/live/', 'https://www.tiktok.com/')).toBe(
      'https://www.tiktok.com/@deadunstable/live',
    );
    expect(normalizeTikTokLiveUrl('https://m.tiktok.com/@a/live')).toBe('https://www.tiktok.com/@a/live');
  });

  it('refuse ce qui n’est pas la page d’un LIVE TikTok', () => {
    for (const url of [
      'https://www.tiktok.com/live',
      'https://www.tiktok.com/tag/live',
      'https://www.tiktok.com/@user',
      'https://www.tiktok.com/@user/live/extra',
      'https://www.tiktok.com/share/@user/live',
      'https://www.tiktok.com/@/live',
      'https://www.tiktok.com/@bad!name/live',
      'https://www.tiktok.com/@abcdefghijklmnopqrstuvwxy/live',
      'https://eviltiktok.com/@user/live',
      'https://www.tiktok.com/@user/video/7591173294007651598',
    ]) {
      expect(normalizeTikTokLiveUrl(url), url).toBeNull();
    }
  });

  it('accepte un nom de compte TikTok de 24 caractères, la limite du serveur', () => {
    expect(normalizeTikTokLiveUrl('https://www.tiktok.com/@abcdefghijklmnopqrstuvwx/live')).toBe(
      'https://www.tiktok.com/@abcdefghijklmnopqrstuvwx/live',
    );
  });

  it('résout une cible TikTok : vidéo, photo ou LIVE', () => {
    expect(normalizeTikTokTargetUrl('https://www.tiktok.com/@livechat/video/7591173294007651598?foo=bar')).toBe(
      'https://www.tiktok.com/@livechat/video/7591173294007651598',
    );
    expect(normalizeTikTokTargetUrl('https://www.tiktok.com/@livechat/live?foo=bar')).toBe(
      'https://www.tiktok.com/@livechat/live',
    );
    expect(normalizeTikTokTargetUrl('https://www.tiktok.com/@livechat')).toBeNull();
  });

  it('envoie l’adresse canonique d’un LIVE TikTok, sans ses paramètres de suivi', () => {
    expect(isIngestTargetAllowedForSource('tiktok', 'https://www.tiktok.com/@livechat/live?request_id=abc')).toBe(true);
    expect(resolveIngestTargetUrl('https://www.tiktok.com/@LiveChat/live?request_id=abc')).toBe(
      'https://www.tiktok.com/@livechat/live',
    );
  });

  it('rejette un faux domaine TikTok', () => {
    expect(normalizeTikTokVideoUrl('https://eviltiktok.com/video/7591173294007651598')).toBeNull();
  });

  it('normalise une URL Twitter/X status', () => {
    expect(normalizeTwitterStatusUrl('https://x.com/livechat/status/2020921090097164393?s=20')).toBe(
      'https://x.com/livechat/status/2020921090097164393',
    );
  });

  it('canonise un statut twitter.com vers x.com', () => {
    expect(normalizeTwitterStatusUrl('https://www.twitter.com/livechat/status/2020921090097164393')).toBe(
      'https://x.com/livechat/status/2020921090097164393',
    );
  });

  it('accepte un statut X en https avec le port 443', () => {
    expect(normalizeTwitterStatusUrl('https://x.com:443/livechat/status/2020921090097164393')).toBe(
      'https://x.com/livechat/status/2020921090097164393',
    );
  });

  it('rejette un statut X en http, ftp, avec port non standard ou userinfo', () => {
    expect(normalizeTwitterStatusUrl('http://x.com/livechat/status/2020921090097164393')).toBeNull();
    expect(normalizeTwitterStatusUrl('ftp://x.com/livechat/status/2020921090097164393')).toBeNull();
    expect(normalizeTwitterStatusUrl('https://x.com:8443/livechat/status/2020921090097164393')).toBeNull();
    expect(normalizeTwitterStatusUrl('https://user:pass@x.com/livechat/status/2020921090097164393')).toBeNull();
  });

  it('rejette un statut X avec un suffixe ou un schéma non http', () => {
    expect(normalizeTwitterStatusUrl('https://x.com/livechat/status/2020921090097164393abc')).toBeNull();
    expect(normalizeTwitterStatusUrl('javascript:alert(1)')).toBeNull();
  });

  it('accepte un statut X suivi d’un chemin', () => {
    expect(normalizeTwitterStatusUrl('https://x.com/livechat/status/2020921090097164393/photo/1')).toBe(
      'https://x.com/livechat/status/2020921090097164393',
    );
  });

  it('refuse une cible hors de la plateforme déclarée', () => {
    expect(isIngestTargetAllowedForSource('youtube', 'https://x.com/livechat/status/2020921090097164393')).toBe(
      false,
    );
    expect(isIngestTargetAllowedForSource('twitter', 'https://www.youtube.com/watch?v=abc123')).toBe(false);
    expect(isIngestTargetAllowedForSource('tiktok', 'https://www.youtube.com/watch?v=abc123')).toBe(false);
  });

  it('accepte une cible de la plateforme déclarée', () => {
    expect(isIngestTargetAllowedForSource('youtube', 'https://youtu.be/abc123')).toBe(true);
    expect(isIngestTargetAllowedForSource('twitter', 'https://x.com/livechat/status/2020921090097164393')).toBe(
      true,
    );
    expect(isIngestTargetAllowedForSource('tiktok', 'https://www.tiktok.com/@livechat/video/7591173294007651598')).toBe(
      true,
    );
  });

  it('laisse passer le fallback générique sans source de plateforme', () => {
    expect(isIngestTargetAllowedForSource(undefined, 'https://example.com/page')).toBe(true);
    expect(isIngestTargetAllowedForSource('context-menu', 'https://example.com/page')).toBe(true);
    expect(isIngestTargetAllowedForSource('popup', 'https://example.com/page')).toBe(true);
  });

  it('rejette une URL Twitter/X non status', () => {
    expect(resolveIngestTargetUrl('https://x.com/home')).toBeNull();
  });

  it('résout une URL ingest prioritaire', () => {
    expect(resolveIngestTargetUrl('https://youtu.be/abc123')).toBe('https://www.youtube.com/watch?v=abc123');
  });

  it('résout une URL ingest YouTube avec timestamp', () => {
    expect(resolveIngestTargetUrl('https://youtu.be/abc123?t=90')).toBe('https://www.youtube.com/watch?v=abc123&t=90');
  });

  it('résout le contexte dans l’ordre link > src > page > tab', () => {
    const resolved = resolveUrlFromContextCandidates({
      pageUrl: 'https://example.com/page',
      tabUrl: 'https://example.com/tab',
      linkUrl: 'https://x.com/livechat/status/2020921090097164393?s=20',
    });

    expect(resolved).toBe('https://x.com/livechat/status/2020921090097164393');
  });

  it('retourne null si le contexte ne contient pas d’URL media supportée', () => {
    const resolved = resolveUrlFromContextCandidates({
      pageUrl: 'https://x.com/home',
      tabUrl: 'https://x.com/home',
    });

    expect(resolved).toBeNull();
  });
});
