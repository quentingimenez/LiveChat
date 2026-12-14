// Harnais de développement : simule le shell Tauri pour afficher l'application
// principale (`web/board.html`) dans un navigateur ordinaire, sans serveur.
// Chargé par `dev/board-mock.html` avant `web/app/main.js`. Jamais embarqué dans
// l'application (le dossier `dev/` est hors de `frontendDist`).
//
// Options de l'URL : ?role=admin|member|guest, ?empty (aucune guilde),
// ?removed (un retrait de guilde en attente au démarrage), ?settings (la page
// Paramètres est demandée au démarrage via board_take_pending_view),
// ?nozone (le shell ne connaît aucun écran : l'éditeur image n'a alors pas de
// zone d'affichage et retombe sur son estimation 1920 × 1080),
// ?update=ready|downloading (état de l'updater au démarrage, visible dans
// Paramètres → Mise à jour) ; ?autoupdate=off désactive l'installation
// automatique pour voir le bandeau de mise à jour en haut de la board.
// ?importing[=<s>] (la première carte est encore en import ; prête après
// <s> secondes, `__mock.finishImport()` / `__mock.failImport()`),
// ?longmedia=<url> / ?longsound=<url> / ?longduration=<s> / ?longexpiry=<s>
// (un long média servi à côté, à l'adresse signée qui expire).
// Depuis la console : `__mock.emit(event, payload)`,
// `__mock.removeGuild(guildId, reason)`, `__mock.finishPlaying()`,
// `__mock.reconnect(guildId)` (coupure puis retour du WebSocket),
// `__mock.restartServer()` (perd les conversions en cours),
// `__mock.openSettings()` (équivalent de l'entrée tray « Paramètres… »),
// `__mock.settings` (réglages simulés).
// Paramètres : settings_get/settings_set (validation des écrans, volumes,
// pause, démarrage automatique, mises à jour automatiques, raccourcis,
// disposition et profil),
// settings_identify_displays, settings_test_media (overlay_busy si un média
// passe), settings_preview_layout (dernier brouillon dans
// `__mock.previewLayouts`), settings_placement_start / settings_placement_cancel
// (`__mock.finishPlacement(zone)` simule la validation sur l'overlay, `null`
// l'annulation), overlay_check_updates et board_take_pending_view.
// Raccourcis perdus : shortcut_conflicts_get (`?lostshortcut` : le raccourci
// d'arrêt refusé par Windows ; `__mock.setShortcutConflicts(list)`).
// Micros de la soundboard : mic_setup_status / mic_setup_run / mic_test_sound
// sur `__mock.mic` (`?mic=missing` : composant absent ; `installed`,
// `unplugged`, `repair`, `disabled` : composant sur le MV7, sur un micro
// débranché seulement, retiré du MV7 par Windows, désactivé ; `two`,
// `refused`, `unchecked` : sur le casque et le MV7, sur le MV7 avec le micro
// Steam refusé, sur le MV7 jamais vu tourner ; `retry` : sur le MV7, le micro
// Steam refusé sans pilote (recochable) ; `silent`, `silentAgain` : sur le
// MV7 seul, où le composant n'a pas démarré, une fois puis de nouveau ; sans
// `?mic` : aucun micro équipé ; le micro « Refus » simule une invite UAC
// refusée, le micro Steam est refusé par la vérification).
// Moteur de la soundboard : section `soundboard` des réglages (patch fusionné
// tel quel) et soundboard_outputs_get (deux sorties, la première par défaut) ;
// vu-mètre : soundboard_meter_start / _stop et soundboard_levels_get (bail de
// 2 s renouvelé par chaque lecture des niveaux ; voix simulée si le micro
// LiveChat est installé et actif, niveau des sons pendant une lecture ou un
// aperçu soundboard_preview).
// Onglet Soundboard : l'API /overlay/soundboard/* (§7.7 de
// docs/rust/server-overlay.md) en mémoire, avec ses refus (invité :
// member_required ; image, vidéo muette ou live : not_audible ; doublons :
// 409 ; pas de route de retrait : tout média sonore du board y est), les
// commandes du moteur (soundboard_play… : lecture simulée, progression
// 10 fois par seconde ; « Sad violin » en préparation sur le serveur,
// « Ah shit… » en échec) et des raccourcis (soundboard_check_accelerator,
// shortcut_conflicts_get : « Fanfare… » perd le sien contre le raccourci de
// board de « Chat qui tombe »). `?readonly` : session en lecture seule d'un
// membre ; `?soundboard=empty` : aucun média sonore sur le board. Console :
// `__mock.soundboard.cache(itemId, état)`, `.refuse(raccourci)`,
// `.mode('overlap')`, `.changed()`.
// Enregistreur de replay : recorder_status / recorder_save / recorder_take_replay
// / recorder_replay_track / recorder_discard_replay (`?recorder` : activé ;
// `__mock.pressSaveReplay()` simule le raccourci « sauver le replay » : un
// échec part en overlay://recorder-save-failed).
// Chaque changement émet `overlay://device-settings` avec une copie profonde.
// Ajouts (lien ou fichier) : le serveur répond 202 puis envoie le résultat
// `overlay://media-ingestion` et `overlay://board-changed`. Selon le nom du
// fichier ou le lien : « big » → 413 pendant l'envoi, « fail » → conversion
// en échec, « dup » → déjà sur le board, « race » → résultat reçu avant le 202,
// « slow » → conversion qui ne finit qu'au bout de 20 s.
// « Jouer une fois » (playOnce) : le média devient un job de lecture, sans
// item de board ni `board.changed`, et le résultat porte `jobId`.
// « Sad violin » n'est pas prêt (media_not_ready).
// Éditeur : `?media` sert une vraie vidéo et un vrai son (dev/fixtures) ;
// POST …/items/{id}/edit et `replaceItemId` à l'envoi créent une copie ou
// remplacent le média de l'item, comme le serveur.
// Appairage : le code NOPSEUDO sans pseudo renvoie display_name_required.
// Codes d'appairage : GET /overlay/admin/pairing-codes sert un code Discord
// actif et un code d'extension expiré ; la révocation et la purge modifient
// cette liste en mémoire. Les membres portent discordUserId.
// Appareils : GET/PATCH/DELETE /overlay/admin/devices et
// POST /overlay/admin/device-codes servent quatre appareils sur trois membres
// (un hors ligne, un obsolète), avec renommage, réglages et révocation en
// mémoire ; l'appareil « toi » refuse sa propre révocation.
// Les médias ont des formats variés (portrait, carré, paysage) pour la
// mosaïque ; « Nope » est une image portrait (1080 × 1920). La coupe locale ferme la
// connexion comme le shell (disabled, puis connecting → connected au retour)
// et le membre « toi » passe hors ligne. `__mock.requests` liste les appels
// guild_api ({ method, path }).
// Administration de guilde : GET /overlay/guild porte `mediaBoard` (occupation,
// quota propre, limite serveur) et `playback` ; PATCH /overlay/admin/settings
// accepte `boardQuotaMb` (refus au-dessus de la limite serveur) ;
// POST /overlay/admin/media-board/clear vide le board, arrête la lecture et
// demande le nom exact de la guilde ; GET /overlay/admin/audit sert un journal
// borné à la guilde ; GET /overlay/queue/history sert les lectures terminées et
// en échec ; les jobs de la file portent `origin` (`board` ou `direct`).
(function () {
  'use strict';

  const role = new URLSearchParams(location.search).get('role') || 'admin';
  const empty = new URLSearchParams(location.search).has('empty');
  // `?latency=1500` slows every server call (not the shell): the rail must
  // switch at once and the board/queue show their loading state.
  // `?n=400` pads the board to N items (older and older clones of the sample
  // ones), to check pagination and the progressive first paint.
  const latency = Math.max(0, Number(new URLSearchParams(location.search).get('latency')) || 0);
  const isAdmin = role === 'admin';
  const isGuest = role === 'guest';
  // `?readonly` : session en lecture seule (invitation) d'un membre : la
  // soundboard se lit et se joue, ses écritures sont refusées.
  const readOnlySession = new URLSearchParams(location.search).has('readonly');

  const membership = (guildId, guildName, extra) =>
    Object.assign(
      { serverUrl: 'https://livechat.exemple.fr', guildId, guildName, clientId: 'c-' + guildId, memberId: 'm-' + guildId, displayName: 'Quentin', role, guestMode: isGuest || readOnlySession, muted: false, active: false },
      extra || {},
    );
  const connection = (status) => ({ status, reason: null, serverVersion: '3.0.0', minVersion: null, guildId: null, clientId: null, sessionMode: readOnlySession ? 'invite_read_only' : 'normal', peers: [], lastError: null });

  // Guild icons: real image files from dev/fixtures (Discord-style tiles), so
  // the rail shows actual pictures like the paired Discord guilds.
  const guildIconUrl = (name) => new URL('./fixtures/' + name, location.href).href;

  const guilds = {
    activeGuildId: empty ? null : '111',
    enabled: true,
    profile: { displayName: 'Quentin', avatar: null },
    guilds: empty
      ? []
      : [
          { membership: membership('111', 'Les Sardines', { active: true, guildIconUrl: guildIconUrl('guild-111.png') }), connection: connection('connected'), statusLabel: 'connecté', playing: true },
          { membership: membership('222', 'GG Squad', { guildIconUrl: guildIconUrl('guild-222.png') }), connection: connection('reconnecting'), statusLabel: 'reconnexion…', playing: false },
          { membership: membership('333', 'TV du salon', { muted: true, guildIconUrl: guildIconUrl('guild-333.png') }), connection: connection('disabled'), statusLabel: 'désactivé', playing: false },
          // An icon that fails to load: the rail falls back to the initials.
          { membership: membership('444', 'L’Escale 🔱', { guildIconUrl: 'https://cdn.discordapp.com/icons/0/missing.png' }), connection: connection('connected'), statusLabel: 'connecté', playing: false },
          // No icon at all: the rail shows Discord's acronym ("Sdb"), not the
          // initials of the first two words ("SD").
          { membership: membership('555', 'Serveur de babz', {}), connection: connection('connected'), statusLabel: 'connecté', playing: false },
        ],
  };

  const now = Date.now();

  // Overlays connected per guild: the header's count must follow the guild, not
  // blink empty while the new guild's info loads.
  const CONNECTED_COUNTS = { 111: 6, 222: 2, 333: 1, 444: 3, 555: 4 };

  // Guild volumes differ: « Réglages de la guilde » must show the active guild's
  // value right after one click, not the previous guild's until the next one.
  const GUILD_VOLUMES = { 111: 0.4, 222: 0.75, 333: 0.5, 444: 1, 555: 1 };

  // `?update=ready|downloading` : état de l'updater au démarrage, visible dans
  // Paramètres → Mise à jour (l'erreur d'installation y est testable aussi).
  // `?autoupdate=off` : installation automatique désactivée, donc bandeau.
  const UPDATE_VERSION = '3.2.0';
  const AUTO_UPDATE = new URLSearchParams(location.search).get('autoupdate') !== 'off';

  function initialUpdate() {
    const flag = new URLSearchParams(location.search).get('update');
    if (flag !== 'ready' && flag !== 'downloading') {
      return { state: 'idle', currentVersion: '3.1.0', availableVersion: null, message: 'Les mises à jour sont vérifiées automatiquement.' };
    }
    return {
      state: flag,
      currentVersion: '3.1.0',
      availableVersion: UPDATE_VERSION,
      message: flag === 'ready' ? `La version ${UPDATE_VERSION} est prête à être installée.` : `Téléchargement de la version ${UPDATE_VERSION}…`,
    };
  }

  const settings = {
    version: '3.1.0',
    update: initialUpdate(),
    displays: [
      { index: 0, key: 'display-0', label: 'Écran 1 — 2560 × 1440 (principal)', width: 2560, height: 1440, primary: true },
      { index: 1, key: 'display-1', label: 'Écran 2 — 1920 × 1080', width: 1920, height: 1080, primary: false },
    ],
    selectedDisplayKey: null,
    volume: 0.8,
    guilds: Object.fromEntries(
      guilds.guilds.map((guild) => {
        const guildId = guild.membership.guildId;
        return [guildId, { volume: GUILD_VOLUMES[guildId] ?? 1, muted: false, mediaMuted: guildId === '111', showText: null, layout: null }];
      }),
    ),
    generalMute: false,
    mediaMuted: false,
    showText: true,
    hoverPreview: true,
    backToTop: true,
    previewAutoplay: true,
    detailAutoplay: true,
    previewSound: false,
    detailSound: false,
    seekBackSec: 5,
    seekForwardSec: 10,
    autoStart: false,
    autoUpdate: AUTO_UPDATE,
    shortcuts: {
      stop: 'CommandOrControl+Shift+S',
      stopLocal: null,
      muteAll: null,
      openBoard: null,
      soundboardStop: null,
      soundboardPause: null,
      soundboardReplay: null,
      soundboardRandom: null,
      soundboardNext: null,
      soundboardPrevious: null,
      soundboardSaveReplay: null,
    },
    layout: { zone: { x: 0, y: 0, width: 1, height: 1 }, align: 'center' },
    placing: false,
    profile: { displayName: 'Quentin', avatar: null },
    soundboard: {
      outputId: null,
      monitor: true,
      micMode: 'voice',
      micOffsetDb: 0,
      micGainDb: 0,
      monitorGainDb: -2,
      voiceLufs: null,
      mode: 'cut',
      muteVoice: false,
      pushToTalk: true,
      pushToTalkKey: 'KeyQ',
      pushToTalkReleaseMs: 300,
    },
    recorder: { enabled: new URLSearchParams(location.search).has('recorder'), seconds: 30 },
  };
  // `?nozone` : aucun écran connu, donc aucune zone d'affichage côté éditeur.
  if (new URLSearchParams(location.search).has('nozone')) {
    settings.displays = [];
  }
  let pendingView = new URLSearchParams(location.search).has('settings') ? 'settings' : null;

  // Media sizes (width, height): portrait, square and wide shapes for the
  // regular grid and the detail panel. Others are 1280 × 720.
  const SIZES = { 1: [1080, 1080], 3: [1080, 1920], 4: [1200, 800], 5: [720, 1280], 6: [2400, 1000], 8: [1080, 1920] };
  const sizeOf = (index) => SIZES[index] || [1280, 720];
  // `?media` : every card serves a real fixture from dev/fixtures (frames cut
  // from sample.mp4, JPEG stills and audio artwork), so thumbnails, the editor
  // and the README screenshots render like the real board.
  const realMedia = new URLSearchParams(location.search).has('media');
  // `?covers` : every video carries a cover image, as the server does once it
  // has made one (the platform thumbnail, or a frame of the video). Its card
  // then shows a still image instead of a `<video>` frozen on a frame.
  const withCovers = new URLSearchParams(location.search).has('covers');
  // `?edited` : one link card is an edited media (content hash, URL kept), so
  // the dialog can prove that re-importing its URL is not a duplicate.
  const withEdited = new URLSearchParams(location.search).has('edited');
  const REAL_MEDIA = { 0: 'sample.mp4', 1: 'media-1.jpg', 2: 'sample.mp3', 3: 'seg-3.mp4', 4: 'media-4.jpg', 5: 'seg-5.mp4', 6: 'seg-6.mp4', 8: 'media-8.jpg' };
  // Actual durations of the fixture files (ffprobe). The driver cards and the
  // detail player read this value, so a wrong duration makes the offset bound
  // and the progress bar disagree with the media being played.
  const REAL_DURATION = { 0: 6, 2: 8, 3: 1.47, 5: 1.47, 6: 1.53 };
  const titles = ['Chat qui tombe', 'Bruh', 'Vine boom', 'Directed by Robert B. Weide', 'Stonks', 'Ah shit, here we go again', null, 'Fanfare de la victoire totale et définitive', 'Nope', 'Sad violin'];
  const kinds = ['video', 'image', 'audio', 'video', 'image', 'video', 'video', 'audio', 'image', 'audio'];
  const items = titles.map((title, index) => ({
    id: 'item-' + index,
    guildId: '111',
    mediaAssetId: 'a' + index,
    mediaUrl: svg(index),
    mediaUrlExpiresAt: now + 3600000,
    title,
    message: index === 0 ? 'aïe' : null,
    createdByName: index % 2 ? 'Léa' : 'Quentin',
    createdByAuthorId: index % 2 ? 'member:m-lea' : 'member:m-111',
    createdByMemberId: index % 2 ? 'm-lea' : 'm-111',
    canEdit: isAdmin || (!isGuest && index % 2 === 0),
    createdAt: new Date(Date.now() - index * 86400000).toISOString(),
    media: { id: 'a' + index, kind: kinds[index], mime: 'x', durationSec: kinds[index] === 'image' ? null : REAL_DURATION[index] ?? 3 + index * 7, width: sizeOf(index)[0], height: sizeOf(index)[1], isVertical: sizeOf(index)[1] > sizeOf(index)[0], sizeBytes: 420000 * (index + 1), sourceUrl: index === 2 ? 'upload:vine-boom.mp3' : index === 3 ? 'https://youtu.be/x' + index : 'https://www.tiktok.com/@x/video/' + index, edited: withEdited && index === 3 },
    favorite: index === 1 || index === 7,
    // « Fanfare… » and « Vine boom » (audio) have an embedded cover.
    artwork: index === 7 || (realMedia && index === 2)
      ? { url: realMedia ? new URL(index === 7 ? './fixtures/art-7.jpg' : './fixtures/art-2.jpg', location.href).href : placeholder(4), width: 480, height: 480 }
      : null,
    // « Directed by… » (a YouTube link) has its platform thumbnail; with
    // `?media` its real video (seg-3.mp4) is shown instead, and `?covers` gives
    // the other videos the cover they would get once the server made one.
    thumbnail: (() => {
      if (index === 3 && !realMedia) {
        return { url: placeholder(5), width: 480, height: 360 };
      }
      if (withCovers && kinds[index] === 'video') {
        return {
          url: new URL('./fixtures/media-1.jpg', location.href).href,
          width: 640,
          height: 360,
        };
      }
      return null;
    })(),
    artworkOnOverlay: false,
    displayDurationSec: null,
    displayScalePercent: null,
    startOffsetSec: null,
  }));
  // Two lives (docs/directs-live.md): no file, a LIVE badge and the last
  // status their platform gave. Launching the offline one is refused.
  for (const [index, title, liveStatus] of [[10, 'Lofi Girl en direct', 'online'], [11, 'Twitch du soir', 'offline']]) {
    items.push({
      id: 'item-' + index,
      guildId: '111',
      mediaAssetId: 'a' + index,
      mediaUrl: null,
      mediaUrlExpiresAt: null,
      title,
      message: null,
      createdByName: 'Quentin',
      createdByAuthorId: 'member:m-111',
      createdByMemberId: 'm-111',
      canEdit: !isGuest,
      createdAt: new Date(Date.now() - index * 86400000).toISOString(),
      media: { id: 'a' + index, kind: 'live', mime: 'video/mp4', durationSec: null, width: 1280, height: 720, isVertical: false, sizeBytes: 0, sourceUrl: index === 10 ? 'https://www.youtube.com/@LofiGirl/live' : 'https://www.twitch.tv/lofigirl', edited: false },
      liveStatus,
      favorite: false,
      artwork: null,
      thumbnail: null,
      artworkOnOverlay: false,
      displayDurationSec: null,
      displayScalePercent: null,
      startOffsetSec: null,
    });
  }

  const paddedSize = Math.max(0, Math.trunc(Number(new URLSearchParams(location.search).get('n')) || 0));
  if (paddedSize > items.length) {
    const templates = items.slice();
    for (let index = items.length; index < paddedSize; index += 1) {
      const source = templates[index % templates.length];
      const clone = JSON.parse(JSON.stringify(source));
      clone.id = 'item-' + index;
      clone.mediaAssetId = 'a' + index;
      clone.media.id = 'a' + index;
      clone.mediaUrl = svg(index);
      clone.title = `${source.title || 'Sans titre'} ${index}`;
      clone.createdAt = new Date(now - index * 86400000).toISOString();
      items.push(clone);
    }
  }

  const queue = {
    playing: { id: 'j0', status: 'playing', title: 'Chat qui tombe', sourceTitle: null, text: null, authorName: 'Léa', durationSec: 30, kind: 'video', origin: 'board', mediaAssetId: 'a0', media: items[0].media, startedAt: new Date(now - 12000).toISOString(), submittedAt: new Date(now - 20000).toISOString() },
    pending: [
      { id: 'j1', status: 'pending', title: 'Stonks', sourceTitle: null, text: null, authorName: 'Max', durationSec: 10, kind: 'image', origin: 'board', mediaAssetId: 'a4', media: items[4].media },
      { id: 'j2', status: 'pending', title: null, sourceTitle: null, text: 'gg les gars', authorName: 'Léa', durationSec: 5, kind: null, origin: 'direct', media: null },
      { id: 'j3', status: 'pending', title: 'Directed by Robert B. Weide', sourceTitle: null, text: null, authorName: 'Invité-42', durationSec: 8, kind: 'video', origin: 'board', mediaAssetId: 'a3', media: items[3].media },
      // Média joué une fois (ou ingéré par un client) : aucun item de board,
      // donc pas de titre de board, mais le titre de la source et les détails
      // du média restent affichés.
      { id: 'j4', status: 'pending', title: null, sourceTitle: 'Vidéo envoyée par un client', text: null, authorName: 'Max', durationSec: 12, kind: 'video', origin: 'once', media: { id: 'a-once', kind: 'video', mime: 'video/mp4', durationSec: 212, width: 1920, height: 1080, isVertical: false, sizeBytes: 12 * 1024 * 1024, sourceUrl: 'https://www.youtube.com/watch?v=dQw4w9WgXcQ', ready: true } },
    ],
  };
  // `GET /overlay/queue/history` : lectures terminées et échecs, du plus récent
  // au plus ancien. Les lectures finies pendant la session s'y ajoutent.
  const queueHistory = [
    { id: 'h0', status: 'done', title: null, sourceTitle: 'Clip envoyé une fois', text: null, authorName: 'Max', durationSec: 12, kind: 'video', origin: 'once', media: { id: 'a-once', kind: 'video', mime: 'video/mp4', durationSec: 95, width: 1920, height: 1080, isVertical: false, sizeBytes: 8 * 1024 * 1024, sourceUrl: 'https://youtu.be/dQw4w9WgXcQ', ready: true }, finishedAt: new Date(now - 6 * 60000).toISOString() },
    { id: 'h1', status: 'done', title: 'Bruh', sourceTitle: null, text: null, authorName: 'Léa', durationSec: 4, kind: 'image', origin: 'board', media: items[1].media, finishedAt: new Date(now - 12 * 60000).toISOString() },
    // Un média retiré de la file : `FAILED` en base, marqué `removedAt`.
    { id: 'h1b', status: 'failed', title: null, sourceTitle: null, text: '« mdr »', authorName: 'Max', durationSec: 5, kind: null, origin: 'direct', media: null, removedAt: new Date(now - 20 * 60000).toISOString(), removedBy: 'Quentin', finishedAt: new Date(now - 20 * 60000).toISOString() },
    { id: 'h2', status: 'failed', title: null, sourceTitle: null, text: 'gg les gars', authorName: 'Max', durationSec: 5, kind: null, origin: 'direct', media: null, finishedAt: new Date(now - 48 * 60000).toISOString() },
    // Autres médias joués une fois : un fichier envoyé, un son, et un média
    // en échec que le serveur ne dit pas prêt (pas de bouton « Ajouter »).
    { id: 'h2b', status: 'done', title: null, sourceTitle: null, text: null, authorName: 'Léa', durationSec: 5, kind: 'image', origin: 'once', media: { id: 'a-once-2', kind: 'image', mime: 'image/png', durationSec: null, width: 1200, height: 800, isVertical: false, sizeBytes: 640 * 1024, sourceUrl: 'upload:capture%20du%20match.png', ready: true }, finishedAt: new Date(now - 55 * 60000).toISOString() },
    { id: 'h2c', status: 'done', title: null, sourceTitle: 'Bruitage de trompette', text: null, authorName: 'Quentin', durationSec: 3, kind: 'audio', origin: 'once', media: { id: 'a-once-3', kind: 'audio', mime: 'audio/mpeg', durationSec: 3, width: null, height: null, isVertical: false, sizeBytes: 90 * 1024, sourceUrl: 'https://example.com/trompette.mp3', ready: true }, finishedAt: new Date(now - 70 * 60000).toISOString() },
    { id: 'h2d', status: 'failed', title: null, sourceTitle: 'Vidéo illisible', text: null, authorName: 'Max', durationSec: 10, kind: 'video', origin: 'once', media: { id: 'a-once-4', kind: 'video', mime: 'video/mp4', durationSec: 10, width: 1280, height: 720, isVertical: false, sizeBytes: 3 * 1024 * 1024, sourceUrl: 'https://example.com/cassee.mp4', ready: false }, finishedAt: new Date(now - 90 * 60000).toISOString() },
    { id: 'h3', status: 'done', title: 'Vine boom', sourceTitle: null, text: null, authorName: 'Quentin', durationSec: 3, kind: 'audio', origin: 'board', media: items[2].media, finishedAt: new Date(now - 3 * 3600000).toISOString() },
  ];

  // `thumbnail` of a history row, as the server signs it: the cover of a video
  // or of an audio, the image itself. The text rows, the failed media and one
  // audio have none; `h2b` points at a picture that does not load, so its tile
  // falls back to the glyph.
  const HISTORY_PICTURES = { h0: placeholder(3), h1: placeholder(1), h2b: './fixtures/missing-history-picture.jpg', h3: placeholder(7) };
  for (const entry of queueHistory) {
    const url = HISTORY_PICTURES[entry.id];
    // No `version`: the marker appended to a `data:` URL would corrupt it.
    entry.thumbnail = url ? { url, width: 320, height: 180 } : null;
  }

  // Guild settings edited from « Réglages » (`PATCH /overlay/admin/settings`).
  let guildName = 'Les Sardines';
  let guestsCanViewBoard = true;
  const guildSettings = { defaultMediaTime: 30, maxMediaTime: null, displayMediaFull: false };
  // Quota propre de la guilde (`null` = limite du serveur).
  const SERVER_BOARD_MAX_BYTES = 5 * 1024 * 1024 * 1024;
  let boardQuotaMb = null;

  function mediaBoardPayload() {
    const usedBytes = items.reduce((sum, item) => sum + (Number(item.media && item.media.sizeBytes) || 0), 0);
    const maxBytes = boardQuotaMb ? boardQuotaMb * 1024 * 1024 : SERVER_BOARD_MAX_BYTES;
    return {
      itemsCount: items.length,
      usedBytes,
      maxBytes,
      remainingBytes: Math.max(0, maxBytes - usedBytes),
      quotaMb: boardQuotaMb,
      serverMaxBytes: SERVER_BOARD_MAX_BYTES,
    };
  }

  // `GET /overlay/admin/audit` : journal d'administration de la guilde, tenu
  // par le panneau serveur et par l'overlay (`actor.method === 'overlay'`).
  const auditEntries = [
    { id: 6, at: new Date(now - 60000).toISOString(), actor: { method: 'overlay', name: 'Quentin' }, action: 'overlay.member_update', method: 'PATCH', path: '/overlay/admin/members/m-lea', status: 200, guildId: '111', clientIp: null },
    { id: 5, at: new Date(now - 8 * 60000).toISOString(), actor: { method: 'secret', name: 'Owner' }, action: 'guild.settings', method: 'PATCH', path: '/admin/api/guilds/111/settings', status: 200, guildId: '111', clientIp: null },
    { id: 4, at: new Date(now - 2 * 3600000).toISOString(), actor: { method: 'discord', name: 'Admin Discord' }, action: 'guild.board_clear', method: 'POST', path: '/admin/api/guilds/111/media-board/clear', status: 200, guildId: '111', clientIp: null },
    { id: 3, at: new Date(now - 26 * 3600000).toISOString(), actor: { method: 'secret', name: 'Owner' }, action: 'guild.member_ban', method: 'POST', path: '/admin/api/guilds/111/members/m-42/ban', status: 200, guildId: '111', clientIp: null },
    { id: 2, at: new Date(now - 3 * 86400000).toISOString(), actor: { method: 'secret', name: 'Owner' }, action: 'guild.invite_create', method: 'POST', path: '/admin/api/guilds/111/invites', status: 200, guildId: '111', clientIp: null },
  ];

  const members = [
    { id: 'm-111', displayName: 'Quentin', avatar: null, role: 'admin', connected: true, deviceCount: 2, lastSeenAt: new Date().toISOString(), createdAt: new Date(now - 90 * 86400000).toISOString(), discordLinked: true, discordUserId: '123456789012345678', isSelf: true },
    { id: 'm-lea', displayName: 'Léa', avatar: null, role: 'member', connected: true, deviceCount: 1, lastSeenAt: new Date().toISOString(), createdAt: new Date(now - 30 * 86400000).toISOString(), discordLinked: true, discordUserId: '234567890123456789', isSelf: false },
    { id: 'm-max', displayName: 'Max', avatar: null, role: 'member', connected: false, deviceCount: 1, lastSeenAt: new Date(now - 7200000).toISOString(), createdAt: new Date(now - 7 * 86400000).toISOString(), discordLinked: false, discordUserId: null, isSelf: false },
    { id: 'm-42', displayName: 'Invité-42', avatar: null, role: 'guest', connected: false, deviceCount: 1, lastSeenAt: null, createdAt: new Date(now - 86400000).toISOString(), discordLinked: false, discordUserId: null, isSelf: false },
  ];
  // Appareils de la guilde (`GET /overlay/admin/devices`) : quatre appareils
  // sur trois membres, un hors ligne (Max, en 3.5.2) et donc obsolète.
  const devices = [
    { id: 'd-111', label: 'Salon principal', memberId: 'm-111', memberName: 'Quentin', role: 'admin', sessionMode: 'normal', connected: true, lastSeenAt: new Date().toISOString(), overlayVersion: '3.7.0', platform: 'windows', guildSettings: { volume: 0.8, mediaMuted: false, paused: false }, isSelf: true },
    { id: 'd-lea', label: 'PC de Léa', memberId: 'm-lea', memberName: 'Léa', role: 'member', sessionMode: 'normal', connected: true, lastSeenAt: new Date(now - 5 * 60000).toISOString(), overlayVersion: '3.7.0', platform: 'windows', guildSettings: { volume: 1, mediaMuted: false, paused: false }, isSelf: false },
    { id: 'd-max', label: 'Salon', memberId: 'm-max', memberName: 'Max', role: 'member', sessionMode: 'normal', connected: false, lastSeenAt: new Date(now - 3 * 3600000).toISOString(), overlayVersion: '3.5.2', platform: 'linux', guildSettings: null, isSelf: false },
    { id: 'd-max-2', label: 'Portable de Max', memberId: 'm-max', memberName: 'Max', role: 'member', sessionMode: 'invite_read_only', connected: true, lastSeenAt: new Date(now - 2 * 60000).toISOString(), overlayVersion: '3.7.0', platform: 'macos', guildSettings: { volume: 0.6, mediaMuted: false, paused: true }, isSelf: false },
  ];
  let nextDeviceCode = 1;
  // Appareils personnels (`GET /overlay/devices`) : ce que « Mon profil » voit
  // pour le membre courant. Ils sont distincts de `devices` (vue admin) pour
  // pouvoir révoquer sans fausser la console d'administration.
  const personalDevices = [
    { id: 'd-111', kind: 'overlay', label: 'Salon principal', connected: true, lastSeenAt: new Date().toISOString(), createdAt: new Date(now - 120 * 86400000).toISOString(), sessionMode: 'normal', overlayVersion: '3.7.0', platform: 'windows', isSelf: true },
    { id: 'd-perso-2', kind: 'overlay', label: 'Portable', connected: false, lastSeenAt: new Date(now - 4 * 86400000).toISOString(), createdAt: new Date(now - 45 * 86400000).toISOString(), sessionMode: 'normal', overlayVersion: '3.6.4', platform: 'macos', isSelf: false },
    { id: 'i-ext', kind: 'extension', label: 'Extension — Brave', connected: false, lastSeenAt: new Date(now - 2 * 3600000).toISOString(), createdAt: new Date(now - 6 * 86400000).toISOString(), isSelf: false },
    { id: 'i-ios', kind: 'ios', label: 'Raccourci iOS - Quentin', connected: false, lastSeenAt: new Date(now - 20 * 60000).toISOString(), createdAt: new Date(now - 3 * 86400000).toISOString(), isSelf: false },
    { id: 'i-android', kind: 'android', label: 'Android - Pixel 8 - a1b2c3', connected: false, lastSeenAt: new Date(now - 8 * 60000).toISOString(), createdAt: new Date(now - 86400000).toISOString(), isSelf: false },
  ];
  // Guild profile edited by « Mon profil »: the mock keeps it between dialogs.
  // It starts linked to the Discord account, as after a personal /pair-code.
  const discordProfile = { displayName: 'Quentin', avatar: null };
  // `?unlinked` starts with a member created without Discord (admin panel).
  const unlinked = new URLSearchParams(location.search).has('unlinked');
  const memberProfile = unlinked
    ? { displayName: 'Quentin', avatar: null, discordLinked: false, discordUserId: null, profileSource: 'custom' }
    : { ...discordProfile, discordLinked: true, discordUserId: '123456789012345678', profileSource: 'discord' };
  const invites = [
    { code: 'K7QXM2PD', role: 'member', maxUses: 1, useCount: 0, expiresAt: new Date(now + 22 * 3600000).toISOString(), revokedAt: null, isActive: true },
    { code: 'P3WN8RTA', role: 'guest', maxUses: 10, useCount: 4, expiresAt: new Date(now + 6 * 86400000).toISOString(), revokedAt: null, isActive: true },
    { code: 'Z9LCV5HE', role: 'admin', maxUses: 1, useCount: 1, expiresAt: null, revokedAt: null, isActive: false },
  ];
  // Codes d'appairage (`pairing_codes`), comme les sert
  // `GET /overlay/admin/pairing-codes` : un code Discord actif et un code
  // d'extension expiré. La purge et la révocation modifient cette liste.
  const pairingCodes = [
    { code: 'PAIR42', guildId: '111', createdByDiscordUserId: '1001', authorName: 'Discordeur', expiresAt: new Date(now + 10 * 60000).toISOString(), usedAt: null, createdAt: new Date(now - 60000).toISOString(), kind: 'discord' },
    { code: 'EXT789', guildId: '111', createdByDiscordUserId: 'member:m-lea', authorName: 'Léa', expiresAt: new Date(now - 60000).toISOString(), usedAt: null, createdAt: new Date(now - 3600000).toISOString(), kind: 'extension' },
  ];
  const pairingCodeActive = (entry) => !entry.usedAt && (!entry.expiresAt || new Date(entry.expiresAt).getTime() > Date.now());
  const pairingCodePayload = (entry) => ({ ...entry, isActive: pairingCodeActive(entry) });

  const permissions = {
    viewBoard: true,
    viewQueue: true,
    play: !isGuest,
    stop: !isGuest,
    addMedia: !isGuest,
    editAnyMedia: isAdmin,
    moderateQueue: isAdmin,
    manageMembers: isAdmin,
    manageInvites: isAdmin,
    manageSettings: isAdmin,
    purgeGuild: isAdmin,
  };

  function svg(index) {
    if (realMedia && REAL_MEDIA[index]) {
      return new URL('./fixtures/' + REAL_MEDIA[index], location.href).href;
    }
    return placeholder(index);
  }

  // Generated image (never a fixture): used for covers and thumbnails, which
  // must stay images even when `?media` maps the media itself to a video.
  function placeholder(index) {
    const hue = (index * 47) % 360;
    const [mediaWidth, mediaHeight] = sizeOf(index);
    const width = 320;
    const height = Math.round((320 * mediaHeight) / mediaWidth);
    return 'data:image/svg+xml,' + encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}"><rect width="${width}" height="${height}" fill="hsl(${hue} 35% 32%)"/><circle cx="${Math.min(60 + index * 20, width - 50)}" cy="${Math.round(height / 2)}" r="46" fill="hsl(${hue} 45% 52%)"/></svg>`);
  }

  // Device settings: the mock validates the same fields as the Rust shell and
  // always answers with a deep copy.
  const ALIGNMENTS = new Set([
    'center', 'top', 'bottom', 'left', 'right', 'top-left', 'top-right', 'bottom-left', 'bottom-right',
  ]);
  const MIN_ZONE_FRACTION = 0.05;
  const fullZone = () => ({ x: 0, y: 0, width: 1, height: 1 });
  // Same rules as `LayoutZone::normalize` in the shell.
  function normalizeZone(zone) {
    const round = (value) => Math.round(value * 10000) / 10000;
    const clamp = (value, min, max) => Math.min(max, Math.max(min, value));
    const width = round(clamp(zone.width, MIN_ZONE_FRACTION, 1));
    const height = round(clamp(zone.height, MIN_ZONE_FRACTION, 1));
    return { x: round(clamp(zone.x, 0, 1 - width)), y: round(clamp(zone.y, 0, 1 - height)), width, height };
  }
  const settingsCopy = () => JSON.parse(JSON.stringify(settings));
  const settingsError = (field, message) => ({ ok: false, field, message, settings: settingsCopy() });
  // Draft layouts sent by the live preview, oldest first.
  const previewLayouts = [];

  // Global shortcuts the shell could not register: `shortcut_conflicts_get`
  // and `overlay://shortcut-conflicts`. `?lostshortcut` starts with the stop
  // shortcut refused by Windows; `__mock.setShortcutConflicts(list)` pushes a
  // new list. The soundboard's own lost hotkeys are added to it
  // (`shortcutConflicts()`, with the Soundboard tab's mock).
  let otherShortcutConflicts = new URLSearchParams(location.search).has('lostshortcut')
    ? [{ accelerator: 'CommandOrControl+Shift+S', source: 'shortcut', reason: 'os_refused' }]
    : [];
  function setShortcutConflicts(list) {
    otherShortcutConflicts = JSON.parse(JSON.stringify(list || []));
    emit('overlay://shortcut-conflicts', shortcutConflicts());
  }

  // Soundboard microphones (settings « Micro (soundboard) », banner of the
  // Soundboard tab): the state the shell reports, changed by `mic_setup_run`
  // as the elevated helper would. `?mic=missing`: a build without the helper;
  // `?mic=installed`: on the MV7; `?mic=unplugged`: only on an unplugged
  // microphone; `?mic=off`: only on a microphone disabled in Windows;
  // `?mic=repair`: Windows took it off the MV7; `?mic=disabled`;
  // `?mic=orphan`: on the MV7 without the installation record;
  // `?mic=two`: on the headset and the MV7; `?mic=refused`: on the MV7,
  // Steam's microphone refused; `?mic=unchecked`: on the MV7, never seen
  // running there; `?mic=retry`: on the MV7, Steam's microphone refused
  // with no driver to tie that to (it is refused so again when ticked);
  // `?mic=silent`: only on the MV7, the component never started there
  // (« Réparer » finds the same: `?mic=silentAgain`). Four microphones at
  // most, as the helper. A run that
  // includes the microphone named « Refus » simulates a refused UAC prompt;
  // Steam's microphone is refused by the check, as on the PC of 2026-12-11.
  // A run tells its steps (`overlay://mic-setup-progress`), restarts the
  // sound (`overlay://mic-devices-changed`) and leaves the state unreadable
  // until it ends, as the shell.
  const micParam = new URLSearchParams(location.search).get('mic');
  const MIC_HEADSET = '{0.0.1.00000000}.{AAAAAAAA-1111-2222-3333-444444444444}';
  const MIC_MV7 = '{0.0.1.00000000}.{6E0A2D4C-1B7F-4A39-9C2E-5D8B7F1A0C33}';
  const MIC_USB = '{0.0.1.00000000}.{DDDDDDDD-0000-0000-0000-000000000000}';
  const MIC_CAM = '{0.0.1.00000000}.{CCCCCCCC-0000-0000-0000-000000000000}';
  const MIC_STEAM = '{0.0.1.00000000}.{B561A736-4331-45AF-B205-C494DBB59FB1}';
  const MIC_MAX = 4;
  const micEquipped = {
    installed: [MIC_MV7],
    disabled: [MIC_MV7],
    orphan: [MIC_MV7],
    unplugged: [MIC_USB],
    off: [MIC_CAM],
    two: [MIC_HEADSET, MIC_MV7],
    refused: [MIC_MV7],
    unchecked: [MIC_MV7],
    retry: [MIC_MV7],
    silent: [MIC_MV7],
    silentAgain: [MIC_MV7],
  };
  const mic = {
    available: micParam !== 'missing',
    unavailableReason: micParam === 'missing' ? 'missing_helper' : null,
    record: ['installed', 'unplugged', 'off', 'repair', 'disabled', 'two', 'refused', 'unchecked', 'retry', 'silent', 'silentAgain'].includes(micParam),
    disabled: micParam === 'disabled',
    equipped: (micEquipped[micParam] || []).map((id) => id.toLowerCase()),
    lost: micParam === 'repair' ? [MIC_MV7.toLowerCase()] : [],
    refused: micParam === 'refused' ? [MIC_STEAM.toLowerCase()] : [],
    unchecked: micParam === 'unchecked' ? [MIC_MV7.toLowerCase()] : [],
    // Steam's driver gives nothing to tie a refusal to: it can be ticked
    // again.
    noDriver: micParam === 'retry',
    retry: micParam === 'retry' ? [MIC_STEAM.toLowerCase()] : [],
    silent: micParam === 'silent' ? [MIC_MV7.toLowerCase()] : [],
    silentAgain: micParam === 'silentAgain' ? [MIC_MV7.toLowerCase()] : [],
    running: false,
    devices: [
      { id: MIC_HEADSET, name: 'Casque (Arctis 7)', default: true, plugged: true },
      { id: MIC_MV7, name: 'Shure MV7', default: false, plugged: true },
      { id: '{0.0.1.00000000}.{BBBBBBBB-0000-0000-0000-000000000000}', name: 'Refus', default: false, plugged: true },
      { id: '{0.0.1.00000000}.{EEEEEEEE-0000-0000-0000-000000000000}', name: 'Interface audio', default: false, plugged: true },
      { id: '{0.0.1.00000000}.{FFFFFFFF-0000-0000-0000-000000000000}', name: 'Micro du portable', default: false, plugged: true },
      { id: MIC_STEAM, name: 'Microphone (Steam Streaming Microphone)', default: false, plugged: true, refuses: true },
      { id: MIC_USB, name: 'Micro USB', default: false, plugged: false },
      { id: MIC_CAM, name: 'Webcam', default: false, plugged: true, off: true },
    ],
  };
  const micHas = (list, id) => list.includes(id.toLowerCase());
  function micCopy() {
    // While a run holds the registry and restarts the sound, the shell
    // reads no state: the active microphones, nothing of ours.
    if (mic.running) {
      return {
        available: false,
        unavailableReason: 'status_failed',
        devices: mic.devices
          .filter((device) => device.plugged && !device.off)
          .map((device) => ({ id: device.id, name: device.name, default: device.default, equipped: false, unchecked: false, lost: false, refused: false, unplugged: false, disabled: false })),
      };
    }
    const devices = mic.devices
      .map((device) => ({
        id: device.id,
        name: device.name,
        default: device.default,
        equipped: micHas(mic.equipped, device.id),
        unchecked: micHas(mic.unchecked, device.id),
        lost: micHas(mic.lost, device.id),
        refused: micHas(mic.refused, device.id),
        retry: micHas(mic.retry, device.id),
        silent: micHas(mic.silent, device.id),
        silentAgain: micHas(mic.silentAgain, device.id),
        unplugged: !device.plugged,
        disabled: Boolean(device.off),
      }))
      .filter((device) => !(device.unplugged || device.disabled) || device.equipped || device.lost);
    // As the shell's voice_mic: the default when it can be heard, else the
    // first equipped one that can.
    const heard = devices.filter(
      (device) => device.equipped && !device.refused && !device.silent && !device.silentAgain && !device.unplugged && !device.disabled,
    );
    const voice = heard.find((device) => device.default) || heard[0] || null;
    return {
      available: mic.available,
      unavailableReason: mic.unavailableReason,
      bundledVersion: 1,
      installed: mic.record,
      installedVersion: mic.record ? 1 : null,
      disabled: mic.disabled,
      needsRepair: mic.record && mic.lost.length > 0,
      orphan: !mic.record && mic.equipped.length > 0,
      devices,
      maxMicrophones: MIC_MAX,
      voiceEndpoint: voice ? voice.id : null,
    };
  }

  // Level meter of the settings (soundboard_meter_start / _stop /
  // soundboard_levels_get): like the shell, a 2 s lease that the start and
  // every poll of a running meter renew (a poll never starts it), a voice
  // that talks in bursts when the LiveChat microphone is on, the sounds'
  // level while one plays. The voice is « learned » once the meter has heard
  // it.
  const METER_LEASE_MS = 2000;
  const meterRun = { until: 0, voice: null, voiceLufs: null, previewUntil: 0 };
  // Like the shell, a hidden or minimised board starts nothing (it answers
  // `off_screen`, not an error) and ends the meter on its next poll.
  function meterStart() {
    if (document.hidden) {
      meterRun.until = 0;
      return Promise.resolve({ voice: 'off_screen' });
    }
    const view = micCopy();
    const equipped = view.devices.some((device) => device.equipped);
    meterRun.voice = !view.installed || !equipped
      ? 'apo_missing'
      : view.disabled || view.needsRepair
        ? 'apo_disabled'
        : view.voiceEndpoint ? 'ok' : 'mic_failed';
    meterRun.until = Date.now() + METER_LEASE_MS;
    return Promise.resolve({ voice: meterRun.voice });
  }
  function meterLevels() {
    if (document.hidden) {
      meterRun.until = 0;
    }
    const running = Date.now() < meterRun.until;
    if (running) {
      meterRun.until = Date.now() + METER_LEASE_MS;
    }
    const t = Date.now() / 1000;
    const talking = running && meterRun.voice === 'ok' && Math.sin(t * 1.3) > -0.2;
    if (talking) {
      meterRun.voiceLufs = -24;
    }
    // A preview counts as if it went to the microphone.
    const sound = soundboardPlayback.playing.some((item) => !item.paused) || Date.now() < meterRun.previewUntil;
    const offset = settings.soundboard.micOffsetDb || 0;
    // Following the voice: the voice over the shell's reference for the
    // sounds (−21 LUFS) plus the offset, at most +12 dB; 0 dB until heard.
    const gain =
      settings.soundboard.micMode === 'fixed'
        ? settings.soundboard.micGainDb
        : meterRun.voiceLufs === null
          ? 0
          : Math.min(12, Math.round(meterRun.voiceLufs - -21 + offset));
    return {
      running,
      voiceDb: talking ? -22 + 8 * Math.sin(t * 9) * Math.sin(t * 2.3) : null,
      soundDb: running && sound && gain !== null ? -14 + gain + 4 * Math.sin(t * 7) : null,
      voiceLufs: meterRun.voiceLufs,
      micGainDb: gain,
    };
  }
  function micRun(payload) {
    const answer = (reason) => ({ ok: reason === null, reason, view: micCopy() });
    if (!mic.available) {
      return answer('unavailable');
    }
    const ids = payload && Array.isArray(payload.endpoints) ? payload.endpoints : [];
    const devices = ids.map((id) => mic.devices.find((device) => device.id.toLowerCase() === String(id).toLowerCase()));
    if (devices.some((device) => device && device.name === 'Refus')) {
      return answer('cancelled');
    }
    switch (payload && payload.action) {
      case 'install':
        if (devices.length === 0 || devices.some((device) => !device)) {
          return answer('bad_endpoint');
        }
        if (devices.length > MIC_MAX) {
          return answer('too_many');
        }
        {
          // Windows runs no effect on Steam's microphone: put back, refused.
          const refusing = devices.filter((device) => device.refuses).map((device) => device.id.toLowerCase());
          const kept = devices.filter((device) => !device.refuses).map((device) => device.id.toLowerCase());
          Object.assign(mic, {
            record: true,
            equipped: kept,
            lost: [],
            refused: mic.noDriver ? mic.refused : [...mic.refused.filter((id) => !refusing.includes(id)), ...refusing],
            retry: mic.noDriver ? [...mic.retry.filter((id) => !refusing.includes(id)), ...refusing] : mic.retry,
            silent: mic.silent.filter((id) => kept.includes(id)),
            silentAgain: mic.silentAgain.filter((id) => kept.includes(id)),
            // The unplugged ones cannot be checked.
            unchecked: kept.filter((id) => !mic.devices.some((device) => device.id.toLowerCase() === id && device.plugged)),
          });
        }
        break;
      case 'repair':
        if (!mic.record) {
          return answer('not_installed');
        }
        Object.assign(mic, { equipped: [...mic.equipped, ...mic.lost], lost: [] });
        // The component still never starts on a silent one.
        if (mic.silent.length > 0) {
          Object.assign(mic, { silentAgain: [...mic.silentAgain, ...mic.silent], silent: [] });
          return answer('not_loaded');
        }
        break;
      case 'uninstall':
        Object.assign(mic, { record: false, disabled: false, equipped: [], lost: [], refused: [], unchecked: [], retry: [], silent: [], silentAgain: [] });
        break;
      case 'disable':
      case 'enable':
        if (!mic.record) {
          return answer('not_installed');
        }
        mic.disabled = payload.action === 'disable';
        break;
      default:
        return answer('bad_request');
    }
    return answer(null);
  }
  // The chime plays when an equipped microphone the component runs on is
  // plugged in and on.
  function micTest() {
    const plugged = mic.devices.some(
      (device) =>
        device.plugged && !device.off && micHas(mic.equipped, device.id) && !micHas(mic.silent, device.id) && !micHas(mic.silentAgain, device.id),
    );
    return !mic.record || mic.disabled || !plugged ? { ok: false, reason: 'mic_idle', readers: 0 } : { ok: true, reason: null, readers: 1 };
  }

  function validAccelerator(value) {
    if (typeof value !== 'string' || /bad/i.test(value)) {
      return false;
    }
    const parts = value.split('+');
    const modifiers = /^(CommandOrControl|Command|Cmd|Control|Ctrl|Alt|Option|Shift|Super|Meta)$/i;
    if (!parts.slice(0, -1).every((part) => modifiers.test(part))) {
      return false;
    }
    return /^[A-Za-z0-9]+$/.test(parts[parts.length - 1]);
  }

  function applySettingsPatch(patch) {
    const input = patch && typeof patch === 'object' ? patch : {};
    const next = settingsCopy();
    if ('selectedDisplayKey' in input) {
      const key = input.selectedDisplayKey;
      if (key !== null && !next.displays.some((display) => display.key === key)) {
        return settingsError('selectedDisplayKey', 'Écran inconnu.');
      }
      next.selectedDisplayKey = key;
    }
    if ('volume' in input) {
      if (typeof input.volume !== 'number' || !Number.isFinite(input.volume)) {
        return settingsError('volume', 'Volume numérique attendu.');
      }
      next.volume = Math.min(1, Math.max(0, input.volume));
    }
    if ('guilds' in input) {
      const patches = input.guilds;
      if (!patches || typeof patches !== 'object') {
        return settingsError('guilds', 'Réglages de guilde invalides.');
      }
      for (const [guildId, own] of Object.entries(patches)) {
        // Unknown guilds are ignored, like the shell's membership lookup.
        const target = next.guilds[guildId];
        if (!target || !own || typeof own !== 'object') {
          continue;
        }
        if ('volume' in own) {
          if (typeof own.volume !== 'number' || !Number.isFinite(own.volume)) {
            return settingsError(`guilds.${guildId}.volume`, 'Volume numérique attendu.');
          }
          target.volume = Math.min(1, Math.max(0, own.volume));
        }
        if (typeof own.mediaMuted === 'boolean') {
          target.mediaMuted = own.mediaMuted;
        }
        if ('showText' in own) {
          target.showText = own.showText === null ? null : Boolean(own.showText);
        }
        if ('layout' in own) {
          target.layout = own.layout === null ? null : { ...(target.layout || next.layout), ...own.layout, zone: { ...(target.layout || next.layout).zone, ...(own.layout.zone || {}) } };
        }
      }
    }
    for (const key of [
      'generalMute',
      'mediaMuted',
      'showText',
      'hoverPreview',
      'backToTop',
      'previewAutoplay',
      'detailAutoplay',
      'previewSound',
      'detailSound',
      'autoStart',
      'autoUpdate',
    ]) {
      if (!(key in input)) {
        continue;
      }
      if (typeof input[key] !== 'boolean') {
        return settingsError(key, 'Valeur booléenne attendue.');
      }
      next[key] = input[key];
    }
    for (const key of ['seekBackSec', 'seekForwardSec']) {
      if (!(key in input)) {
        continue;
      }
      const value = input[key];
      if (!Number.isInteger(value) || value < 1 || value > 300) {
        return settingsError(key, 'Entier entre 1 et 300 attendu.');
      }
      next[key] = value;
    }
    if ('shortcuts' in input) {
      const shortcuts = input.shortcuts;
      if (shortcuts === null) {
        next.shortcuts = {
          stop: null, stopLocal: null, muteAll: null, openBoard: null,
          soundboardStop: null, soundboardPause: null, soundboardReplay: null, soundboardRandom: null, soundboardNext: null, soundboardPrevious: null, soundboardSaveReplay: null,
        };
      } else if (!shortcuts || typeof shortcuts !== 'object') {
        return settingsError('shortcuts', 'Raccourcis invalides.');
      } else {
        for (const [action, value] of Object.entries(shortcuts)) {
          if (!(action in next.shortcuts)) {
            return settingsError(`shortcuts.${action}`, 'Raccourci inconnu.');
          }
          if (value !== null && !validAccelerator(value)) {
            return settingsError(`shortcuts.${action}`, 'Raccourci invalide.');
          }
          next.shortcuts[action] = value;
        }
        // Like the shell: one accelerator cannot drive two actions.
        const taken = new Map();
        for (const [action, value] of Object.entries(next.shortcuts)) {
          if (!value) {
            continue;
          }
          if (taken.has(value)) {
            const field = action in shortcuts ? action : taken.get(value);
            return settingsError(`shortcuts.${field}`, 'Ce raccourci sert déjà à une autre action.');
          }
          taken.set(value, action);
        }
      }
    }
    if (input.soundboard && typeof input.soundboard === 'object') {
      Object.assign(next.soundboard, input.soundboard);
    }
    if ('layout' in input) {
      const layout = input.layout;
      if (layout === null) {
        next.layout = { zone: fullZone(), align: 'center' };
      } else if (!layout || typeof layout !== 'object') {
        return settingsError('layout', 'objet JSON attendu');
      } else {
        // Like the shell, other keys are ignored.
        if ('align' in layout) {
          if (layout.align === null) {
            next.layout.align = 'center';
          } else if (ALIGNMENTS.has(layout.align)) {
            next.layout.align = layout.align;
          } else {
            return settingsError('layout.align', 'alignement inconnu');
          }
        }
        if ('zone' in layout) {
          const zone = layout.zone;
          if (zone === null) {
            next.layout.zone = fullZone();
          } else if (!zone || typeof zone !== 'object' || Array.isArray(zone)) {
            return settingsError('layout.zone', 'objet JSON ou null attendu');
          } else {
            const merged = { ...next.layout.zone };
            for (const key of ['x', 'y', 'width', 'height']) {
              if (!(key in zone)) {
                continue;
              }
              if (typeof zone[key] !== 'number' || !Number.isFinite(zone[key])) {
                return settingsError(`layout.zone.${key}`, 'nombre attendu');
              }
              merged[key] = zone[key];
            }
            next.layout.zone = normalizeZone(merged);
          }
        }
      }
    }
    if ('profile' in input) {
      const profile = input.profile;
      if (profile === null) {
        next.profile = { displayName: null, avatar: null };
      } else if (!profile || typeof profile !== 'object') {
        return settingsError('profile', 'Profil invalide.');
      } else {
        for (const [key, value] of Object.entries(profile)) {
          if (key !== 'displayName' && key !== 'avatar') {
            return settingsError(`profile.${key}`, 'Champ de profil inconnu.');
          }
          if (value !== null && typeof value !== 'string') {
            return settingsError(`profile.${key}`, 'Valeur invalide.');
          }
          next.profile[key] = value;
        }
      }
    }
    if ('recorder' in input) {
      const recorder = input.recorder;
      if (recorder === null) {
        next.recorder = { enabled: false, seconds: 30 };
      } else if (!recorder || typeof recorder !== 'object') {
        return settingsError('recorder', 'objet JSON ou null attendu');
      } else {
        if ('enabled' in recorder) {
          if (typeof recorder.enabled !== 'boolean') {
            return settingsError('recorder.enabled', 'valeur booléenne attendue');
          }
          next.recorder.enabled = recorder.enabled;
        }
        if ('seconds' in recorder) {
          if (!Number.isInteger(recorder.seconds) || recorder.seconds < 5 || recorder.seconds > 120) {
            return settingsError('recorder.seconds', 'entier entre 5 et 120 attendu');
          }
          next.recorder.seconds = recorder.seconds;
        }
      }
    }
    Object.assign(settings, next);
    emit('overlay://device-settings', settingsCopy());
    return { ok: true, settings: settingsCopy() };
  }

  // Mock updater: a check finds 3.2.0, downloads it, then it waits to be installed.
  function setUpdate(state, availableVersion, message) {
    settings.update = { state, currentVersion: settings.version, availableVersion, message };
    emit('overlay://device-settings', settingsCopy());
    return { ...settings.update };
  }

  function checkForUpdate() {
    if (settings.update.state === 'ready') {
      return Promise.resolve({ ...settings.update });
    }
    setUpdate('checking', null, 'Recherche d’une mise à jour…');
    return delay(300)
      .then(() => setUpdate('downloading', '3.2.0', 'Téléchargement de la version 3.2.0…'))
      .then(() => delay(600))
      .then(() => setUpdate('ready', '3.2.0', 'La version 3.2.0 est prête à être installée.'));
  }

  // --- Soundboard: server API (docs/rust/server-overlay.md §7.7), audio
  // engine (P4) and shortcuts (P5). One soundboard per guild for the member,
  // in memory; every accepted write emits `overlay://soundboard-changed`, as
  // the shell relays it once its own sync is done.
  // The soundboard is implicit: every board media of the guild with a sound is
  // in it, new ones included. `board.entries` only keeps what the member set
  // (category, volume, shortcut) and the place; the others follow in board
  // order with the defaults. « Nope » is an image and the untitled video is
  // silent: neither is in the soundboard.
  const SOUNDBOARD_LIMITS = { categories: 50 };
  const SILENT_ITEMS = new Set(['item-6']);
  const soundboards = new Map();
  let nextSoundboardCategory = 1;
  // `?soundboard=empty` : la soundboard de « Les Sardines » commence vide.
  // (nothing audible on the board, so nothing in the soundboard).
  const emptySoundboard = new URLSearchParams(location.search).get('soundboard') === 'empty';

  function isAudible(item) {
    if (emptySoundboard || !item.media) {
      return false;
    }
    return item.media.kind === 'audio' || (item.media.kind === 'video' && !SILENT_ITEMS.has(item.id));
  }

  function soundboardOf(guildId) {
    const key = guildId || '111';
    if (!soundboards.has(key)) {
      soundboards.set(
        key,
        key === '111' && !emptySoundboard
          ? {
              categories: [
                { id: 'sc-memes', name: 'Mèmes', position: 0, randomAccelerator: 'CommandOrControl+Alt+M' },
                { id: 'sc-fx', name: 'Bruitages', position: 1, randomAccelerator: null },
                { id: 'sc-intro', name: 'Intros', position: 2, randomAccelerator: null },
              ],
              entries: [
                { itemId: 'item-2', categoryId: 'sc-memes', position: 0, volume: 100, accelerator: 'CommandOrControl+Alt+1' },
                { itemId: 'item-0', categoryId: 'sc-memes', position: 1, volume: 80, accelerator: 'CommandOrControl+Alt+2' },
                { itemId: 'item-5', categoryId: 'sc-memes', position: 2, volume: 100, accelerator: null },
                // « Fanfare… » takes the board shortcut of « Chat qui tombe »:
                // the shell cannot register it (lost shortcut).
                { itemId: 'item-7', categoryId: 'sc-fx', position: 3, volume: 140, accelerator: 'CommandOrControl+Shift+1' },
                // « Directed by… » has no row: it comes last, in no category.
                { itemId: 'item-9', categoryId: null, position: 4, volume: 60, accelerator: null },
              ],
            }
          : { categories: [], entries: [] },
      );
    }
    return soundboards.get(key);
  }

  function soundboardItem(item) {
    return {
      title: item.title,
      kind: item.media.kind,
      assetId: item.mediaAssetId,
      durationSec: item.media.durationSec,
      // Like the server: an import in progress, or one that failed.
      processing: Boolean(item.processing),
      failed: Boolean(item.failed),
      mediaUrl: item.mediaUrl,
      mediaUrlExpiresAt: item.mediaUrlExpiresAt,
      artwork: item.artwork ? { ...item.artwork } : null,
      favorite: Boolean(item.favorite),
    };
  }

  function boardItem(guildId, itemId) {
    return items.find((item) => item.id === itemId && (item.guildId || '111') === (guildId || '111')) || null;
  }

  // What the soundboard holds, in order: the member's rows by position, then
  // the audible board media with no row, in board order (the server's list).
  function soundboardList(guildId) {
    const board = soundboardOf(guildId);
    const audible = items.filter((item) => (item.guildId || '111') === (guildId || '111') && isAudible(item));
    const ids = new Set(audible.map((item) => item.id));
    const rows = board.entries.filter((entry) => ids.has(entry.itemId)).sort((left, right) => left.position - right.position);
    const known = new Set(rows.map((entry) => entry.itemId));
    const fresh = audible
      .filter((item) => !known.has(item.id))
      .map((item) => ({ itemId: item.id, categoryId: null, position: 0, volume: 100, accelerator: null }));
    return rows.concat(fresh).map((entry, position) => ({ ...entry, position }));
  }

  function soundboardEntry(guildId, entry) {
    const item = boardItem(guildId, entry.itemId);
    return item ? { ...entry, item: soundboardItem(item) } : null;
  }

  function soundboardBody(guildId) {
    const board = soundboardOf(guildId);
    return {
      guildId: guildId || '111',
      categories: board.categories.map((category) => ({ ...category })),
      entries: soundboardList(guildId).map((entry) => soundboardEntry(guildId, entry)).filter(Boolean),
      limits: { ...SOUNDBOARD_LIMITS },
    };
  }

  const sameAccelerator = (left, right) => String(left || '').toLowerCase() === String(right || '').toLowerCase();

  // A 1–64 character value after trim, without control characters.
  function soundboardText(value) {
    if (typeof value !== 'string') {
      return null;
    }
    const text = value.trim();
    const length = Array.from(text).length;
    return length >= 1 && length <= 64 && !/[\u0000-\u001f\u007f]/.test(text) ? text : null;
  }

  function acceleratorTakenInSoundboard(board, accelerator, { itemId, categoryId } = {}) {
    return (
      board.entries.some((entry) => entry.itemId !== itemId && sameAccelerator(entry.accelerator, accelerator)) ||
      board.categories.some((category) => category.id !== categoryId && sameAccelerator(category.randomAccelerator, accelerator))
    );
  }

  function soundboardChanged(guildId) {
    setTimeout(() => {
      emit('overlay://soundboard-changed', { guildId: guildId || '111' });
      emit('overlay://shortcut-conflicts', shortcutConflicts());
      emit('overlay://soundboard-cache', soundboardCache());
    }, 120);
  }

  function soundboardApi(payload) {
    const { method, path } = payload;
    const guildId = payload.guildId || '111';
    const body = payload.body || {};
    const done = (value, status = 200) => ({ ok: true, status, body: value });
    const refuse = (status, error) => ({ ok: false, status, body: { error } });
    if (method !== 'GET' && readOnlySession) {
      return refuse(403, 'read_only_session');
    }
    if (isGuest) {
      return refuse(403, 'member_required');
    }
    const board = soundboardOf(guildId);
    if (path === '/overlay/soundboard' && method === 'GET') {
      return done(soundboardBody(guildId));
    }
    const entryPath = /^\/overlay\/soundboard\/entries\/([^/]+)$/.exec(path);
    if (entryPath) {
      const itemId = decodeURIComponent(entryPath[1]);
      if (method !== 'PUT') {
        // A sound cannot leave the soundboard: there is no DELETE route.
        return refuse(405, 'method_not_allowed');
      }
      if (method === 'PUT') {
        const item = boardItem(guildId, itemId);
        if (!item) {
          return refuse(404, 'item_not_found');
        }
        const categoryId = body.categoryId === undefined ? null : body.categoryId;
        if (categoryId !== null && !board.categories.some((category) => category.id === categoryId)) {
          return refuse(404, 'category_not_found');
        }
        const volume = body.volume === undefined ? 100 : body.volume;
        const accelerator = body.accelerator === undefined || body.accelerator === null ? null : soundboardText(body.accelerator);
        if (!Number.isInteger(volume) || volume < 0 || volume > 200 || (body.accelerator && accelerator === null)) {
          return refuse(400, 'invalid_payload');
        }
        if (!isAudible(item)) {
          return refuse(422, 'not_audible');
        }
        if (accelerator && acceleratorTakenInSoundboard(board, accelerator, { itemId })) {
          return refuse(409, 'accelerator_taken');
        }
        // Setting a sound that has no row yet also gives a row to the ones
        // before it, so the visible order does not move.
        const list = soundboardList(guildId);
        const rank = list.findIndex((value) => value.itemId === itemId);
        if (rank < 0) {
          return refuse(404, 'item_not_found');
        }
        if (!board.entries.some((row) => row.itemId === itemId)) {
          for (const value of list.slice(0, rank + 1)) {
            if (!board.entries.some((row) => row.itemId === value.itemId)) {
              board.entries.push({ ...value });
            }
          }
        }
        const entry = board.entries.find((row) => row.itemId === itemId);
        Object.assign(entry, { categoryId, volume, accelerator });
        soundboardChanged(guildId);
        return done({ entry: soundboardEntry(guildId, { ...entry, position: rank }) });
      }
    }
    if (path === '/overlay/soundboard/categories' && method === 'POST') {
      const name = soundboardText(body.name);
      const randomAccelerator = body.randomAccelerator ? soundboardText(body.randomAccelerator) : null;
      if (!name || (body.randomAccelerator && !randomAccelerator)) {
        return refuse(400, 'invalid_payload');
      }
      if (board.categories.some((category) => category.name.toLowerCase() === name.toLowerCase())) {
        return refuse(409, 'category_name_taken');
      }
      if (randomAccelerator && acceleratorTakenInSoundboard(board, randomAccelerator)) {
        return refuse(409, 'accelerator_taken');
      }
      if (board.categories.length >= SOUNDBOARD_LIMITS.categories) {
        return refuse(409, 'soundboard_categories_full');
      }
      const category = { id: 'sc-new-' + nextSoundboardCategory++, name, position: board.categories.length, randomAccelerator };
      board.categories.push(category);
      soundboardChanged(guildId);
      return done({ category: { ...category } }, 201);
    }
    const categoryPath = /^\/overlay\/soundboard\/categories\/([^/]+)$/.exec(path);
    if (categoryPath) {
      const categoryId = decodeURIComponent(categoryPath[1]);
      const category = board.categories.find((value) => value.id === categoryId);
      if (!category) {
        return refuse(404, 'category_not_found');
      }
      if (method === 'DELETE') {
        board.categories = board.categories.filter((value) => value.id !== categoryId);
        board.categories.forEach((value, position) => {
          value.position = position;
        });
        board.entries.forEach((entry) => {
          if (entry.categoryId === categoryId) {
            entry.categoryId = null;
          }
        });
        soundboardChanged(guildId);
        return done({ categoryId, deleted: true });
      }
      if (method === 'PATCH') {
        const name = body.name === undefined ? category.name : soundboardText(body.name);
        const randomAccelerator =
          body.randomAccelerator === undefined ? category.randomAccelerator : body.randomAccelerator === null ? null : soundboardText(body.randomAccelerator);
        if (!name || (body.randomAccelerator && !randomAccelerator)) {
          return refuse(400, 'invalid_payload');
        }
        if (board.categories.some((value) => value.id !== categoryId && value.name.toLowerCase() === name.toLowerCase())) {
          return refuse(409, 'category_name_taken');
        }
        if (randomAccelerator && acceleratorTakenInSoundboard(board, randomAccelerator, { categoryId })) {
          return refuse(409, 'accelerator_taken');
        }
        Object.assign(category, { name, randomAccelerator });
        soundboardChanged(guildId);
        return done({ category: { ...category } });
      }
    }
    if (path === '/overlay/soundboard/order' && method === 'PUT') {
      const categories = Array.isArray(body.categories) ? body.categories : null;
      const entries = Array.isArray(body.entries) ? body.entries : null;
      const sameSet = (names, ids) =>
        names && names.length === ids.length && new Set(names).size === names.length && names.every((name) => ids.includes(name));
      const listed = soundboardList(guildId);
      if (!sameSet(categories, board.categories.map((value) => value.id)) || !sameSet(entries, listed.map((value) => value.itemId))) {
        return refuse(409, 'order_mismatch');
      }
      board.categories.sort((left, right) => categories.indexOf(left.id) - categories.indexOf(right.id));
      board.categories.forEach((value, position) => {
        value.position = position;
      });
      // Every sound of the order gets a row, as the server does.
      board.entries = entries.map((itemId, position) => ({
        ...(listed.find((value) => value.itemId === itemId) || {}),
        ...(board.entries.find((row) => row.itemId === itemId) || {}),
        itemId,
        position,
      }));
      soundboardChanged(guildId);
      return done({ updated: true });
    }
    return refuse(404, 'request_error');
  }

  // Sound states of the engine (P4): « Sad violin » is still converted by the
  // server, « Ah shit… » failed; every other sound is ready (fetched while it
  // plays, nothing is kept on the device).
  const soundboardCacheStates = emptySoundboard ? {} : { 'item-9': 'pending', 'item-5': 'failed' };

  // Like the engine (`soundboard/sounds.rs`): the media of a failed import is
  // failed, one the server still converts is pending.
  function engineCacheState(itemId) {
    const item = boardItem(guilds.activeGuildId, itemId);
    if (item && item.failed) {
      return 'failed';
    }
    if (item && item.processing) {
      return 'pending';
    }
    return soundboardCacheStates[itemId] || 'ready';
  }

  function soundboardCache() {
    const entries = soundboardList(guilds.activeGuildId);
    return { items: Object.fromEntries(entries.map((entry) => [entry.itemId, engineCacheState(entry.itemId)])) };
  }

  // Engine playback (P4): progress events at most 10 times a second while a
  // sound plays, like the shell.
  const soundboardPlayback = { playing: [], mode: 'cut' };
  const soundboardHistory = [];
  let soundboardTimer = null;

  function playbackCopy() {
    return { playing: soundboardPlayback.playing.map((sound) => ({ ...sound })), mode: soundboardPlayback.mode };
  }

  function publishPlayback() {
    emit('overlay://soundboard-playback', playbackCopy());
  }

  function tickPlayback() {
    for (const sound of soundboardPlayback.playing) {
      if (!sound.paused) {
        sound.positionMs = Math.min(sound.durationMs, sound.positionMs + 100);
      }
    }
    soundboardPlayback.playing = soundboardPlayback.playing.filter((sound) => sound.positionMs < sound.durationMs);
    publishPlayback();
    if (soundboardPlayback.playing.length === 0) {
      clearInterval(soundboardTimer);
      soundboardTimer = null;
    }
  }

  function activeSoundboardEntries() {
    return soundboardList(guilds.activeGuildId);
  }

  function startSound(itemId) {
    const entry = activeSoundboardEntries().find((value) => value.itemId === itemId);
    const item = entry ? boardItem(guilds.activeGuildId, itemId) : null;
    if (!entry || !item) {
      return Promise.reject('unknown_item');
    }
    if (engineCacheState(itemId) !== 'ready') {
      return Promise.reject('not_cached');
    }
    const sound = { itemId, positionMs: 0, durationMs: Math.round((item.media.durationSec || 3) * 1000), paused: false };
    soundboardPlayback.playing = soundboardPlayback.mode === 'overlap' ? soundboardPlayback.playing.concat(sound) : [sound];
    soundboardHistory.push(itemId);
    publishPlayback();
    if (!soundboardTimer) {
      soundboardTimer = setInterval(tickPlayback, 100);
    }
    return Promise.resolve(null);
  }

  // The settings' test sound (soundboard_preview): found like a play, heard
  // in the headphones only, so never in the board's playback; a new one
  // replaces the previous one, soundboard_stop ends it.
  function previewSound(itemId) {
    const entry = activeSoundboardEntries().find((value) => value.itemId === itemId);
    const item = entry ? boardItem(guilds.activeGuildId, itemId) : null;
    if (!entry || !item) {
      return Promise.reject('unknown_item');
    }
    if ((soundboardCacheStates[itemId] || 'ready') !== 'ready') {
      return Promise.reject('not_cached');
    }
    meterRun.previewUntil = Date.now() + Math.round((item.media.durationSec || 3) * 1000);
    return Promise.resolve(null);
  }

  // Like the shell (P4): nothing to pick from is `unknown_item`, nothing
  // ready (still converted by the server, or failed) `not_cached`.
  function stepSound(delta) {
    if (activeSoundboardEntries().length === 0) {
      return Promise.reject('unknown_item');
    }
    const entries = activeSoundboardEntries().filter((entry) => engineCacheState(entry.itemId) === 'ready');
    if (entries.length === 0) {
      return Promise.reject('not_cached');
    }
    const last = soundboardHistory[soundboardHistory.length - 1];
    const index = entries.findIndex((entry) => entry.itemId === last);
    const next = entries[(index + delta + entries.length) % entries.length] || entries[0];
    return startSound(next.itemId);
  }

  function randomSound(categoryId) {
    const candidates = activeSoundboardEntries().filter((entry) => categoryId === null || entry.categoryId === categoryId);
    if (candidates.length === 0) {
      return Promise.reject('unknown_item');
    }
    const pool = candidates.filter((entry) => engineCacheState(entry.itemId) === 'ready');
    return pool.length > 0 ? startSound(pool[Math.floor(Math.random() * pool.length)].itemId) : Promise.reject('not_cached');
  }

  // Shortcuts, like the shell's plan (P5, `shortcuts/plan.rs`): strongest
  // first, the manual reload, the device settings, the soundboard actions of
  // the settings and the board's media shortcuts all win over the
  // soundboard's sounds and categories.
  const MANUAL_RELOAD = { accelerator: 'CommandOrControl+Shift+Alt+R', label: "Recharger l'overlay" };
  const SETTINGS_SHORTCUTS = [
    ['stop', 'shortcut', 'Arrêter le média pour tous'],
    ['stopLocal', 'shortcut', 'Arrêter le média chez moi'],
    ['muteAll', 'shortcut', 'Couper tous les médias ici'],
    ['openBoard', 'shortcut', 'Ouvrir la board'],
    ['soundboardStop', 'soundboard_local', 'Soundboard : arrêter les sons'],
    ['soundboardPause', 'soundboard_local', 'Soundboard : pause ou reprise'],
    ['soundboardReplay', 'soundboard_local', 'Soundboard : rejouer le dernier son'],
    ['soundboardRandom', 'soundboard_local', 'Soundboard : son aléatoire'],
    ['soundboardNext', 'soundboard_local', 'Soundboard : son suivant'],
    ['soundboardPrevious', 'soundboard_local', 'Soundboard : son précédent'],
  ];
  // The shell only knows a media binding's item id.
  const MEDIA_BINDING_LABEL = 'Média du board';
  const STRONGER_THAN_SOUNDBOARD = new Set(['manual_reload', 'shortcut', 'soundboard_local', 'media_binding']);
  const mediaBindings = { 'CommandOrControl+Shift+1': 'item-0' };
  // `__mock.soundboard.osRefused` : raccourcis que Windows refuse.
  const osRefused = new Set();

  function shortcutOwner(accelerator, { itemId, categoryId } = {}) {
    if (sameAccelerator(MANUAL_RELOAD.accelerator, accelerator)) {
      return { source: 'manual_reload', label: MANUAL_RELOAD.label };
    }
    for (const [key, source, label] of SETTINGS_SHORTCUTS) {
      if (sameAccelerator(settings.shortcuts[key], accelerator)) {
        return { source, label };
      }
    }
    if (Object.keys(mediaBindings).some((key) => sameAccelerator(key, accelerator))) {
      return { source: 'media_binding', label: MEDIA_BINDING_LABEL };
    }
    const board = soundboardOf(guilds.activeGuildId);
    for (const entry of board.entries) {
      if (entry.itemId !== itemId && sameAccelerator(entry.accelerator, accelerator)) {
        const item = boardItem(guilds.activeGuildId, entry.itemId);
        return { source: 'soundboard_sound', label: (item && item.title) || 'Son' };
      }
    }
    for (const category of board.categories) {
      if (category.id !== categoryId && sameAccelerator(category.randomAccelerator, accelerator)) {
        return { source: 'soundboard_category', label: category.name };
      }
    }
    return null;
  }

  // Soundboard hotkeys of the active guild that the shell cannot register:
  // taken by a stronger shortcut, or refused by Windows.
  function shortcutConflicts() {
    const others = JSON.parse(JSON.stringify(otherShortcutConflicts));
    // A guest has no soundboard, so the shell registers none of its hotkeys.
    if (isGuest) {
      return others;
    }
    const board = soundboardOf(guilds.activeGuildId);
    const lost = [];
    const check = (accelerator, source, target) => {
      if (!accelerator) {
        return;
      }
      if (osRefused.has(accelerator.toLowerCase())) {
        lost.push({ accelerator, source, ...target, reason: 'os_refused' });
        return;
      }
      const owner = shortcutOwner(accelerator, { itemId: '\u0000', categoryId: '\u0000' });
      if (owner && STRONGER_THAN_SOUNDBOARD.has(owner.source)) {
        lost.push({ accelerator, source, ...target, reason: 'conflict', winner: owner.label });
      }
    };
    board.entries.forEach((entry) => check(entry.accelerator, 'soundboard_sound', { itemId: entry.itemId }));
    board.categories.forEach((category) => check(category.randomAccelerator, 'soundboard_category', { categoryId: category.id }));
    return others.concat(lost);
  }

  function checkAccelerator(payload) {
    const owner = shortcutOwner(payload.accelerator, { itemId: payload.itemId, categoryId: payload.categoryId });
    return owner ? { ok: false, conflict: owner } : { ok: true };
  }

  const soundboardMock = {
    soundboards,
    playback: soundboardPlayback,
    osRefused,
    // `__mock.soundboard.cache('item-9', 'ready')` : état d'un son pour le
    // moteur (prêt, en préparation sur le serveur, en échec).
    cache(itemId, state) {
      soundboardCacheStates[itemId] = state;
      emit('overlay://soundboard-cache', soundboardCache());
    },
    // `__mock.soundboard.refuse('CommandOrControl+Alt+1')` : Windows refuse ce raccourci.
    refuse(accelerator) {
      osRefused.add(String(accelerator).toLowerCase());
      emit('overlay://shortcut-conflicts', shortcutConflicts());
    },
    // `__mock.soundboard.mode('overlap')` : les sons se superposent.
    mode(mode) {
      soundboardPlayback.mode = mode === 'overlap' ? 'overlap' : 'cut';
      publishPlayback();
    },
    // `__mock.soundboard.changed()` : un autre appareil du membre a modifié la soundboard.
    changed(guildId) {
      soundboardChanged(guildId || guilds.activeGuildId);
    },
  };

  function api(payload) {
    const { method, path } = payload;
    const ok = (body) => ({ ok: true, status: 200, body });
    if (path === '/overlay/soundboard' || path.startsWith('/overlay/soundboard/')) {
      return soundboardApi(payload);
    }
    function sameSourceUrl(left, right) {
      try {
        const a = new URL(left);
        const b = new URL(right);
        if (a.protocol !== 'http:' && a.protocol !== 'https:') {
          return false;
        }
        if (b.protocol !== 'http:' && b.protocol !== 'https:') {
          return false;
        }
        a.hash = '';
        b.hash = '';
        return a.href === b.href;
      } catch {
        return false;
      }
    }
    if (path === '/overlay/media-board/uploads/lookup' && method === 'POST') {
      const sha256 = String((payload.body && payload.body.sha256) || '').toLowerCase();
      return ok({
        cached: sha256 === CACHED_UPLOAD_SHA || sha256 === BOARDED_UPLOAD_SHA,
        onBoard: sha256 === BOARDED_UPLOAD_SHA,
      });
    }
    if (path === '/overlay/media-board/cache' && method === 'POST') {
      // Global lookup: every source on the board, plus one media cached by an
      // ingest client that never reached this board. This second URL is what
      // distinguishes a real server lookup from the old board-only check.
      const url = String((payload.body && payload.body.url) || '');
      const cached = items.some((item) => sameSourceUrl(item.media.sourceUrl, url))
        || sameSourceUrl(url, 'https://www.tiktok.com/@cached/video/9');
      return ok({ cached });
    }
    if (path === '/overlay/media-board/items' && method === 'POST') {
      const body = payload.body || {};
      const duration = playOnceDisplayDuration(body);
      if (!duration.ok) {
        return { ok: false, status: 400, body: { error: 'invalid_payload', message: duration.message } };
      }
      const url = String(body.url || '');
      // A bypass refreshes the original card in place. An edited card points a
      // different asset, so re-importing its URL adds the original as a second
      // card, exactly like the server's `(guild, asset)` deduplication.
      const refreshed = body.forceRefresh
        ? items.find((item) => item.guildId === payload.guildId
          && item.media.edited !== true
          && sameSourceUrl(item.media.sourceUrl, url))
        : null;
      return acceptIngestion({ guildId: payload.guildId, name: url, url, title: body.title, message: body.playOnce ? body.message : null, contentType: 'video/mp4', received: 0, playOnce: Boolean(body.playOnce), displayDurationSec: duration.value, forceRefresh: Boolean(body.forceRefresh), refreshItemId: refreshed ? refreshed.id : null });
    }
    if (path === '/overlay/say' && method === 'POST') {
      // Speech synthesis (/dire). A text containing "panne" fails like a
      // broken Piper, to preview the error state.
      const body = payload.body || {};
      const spoken = String(body.text || '').split(/\s+/).filter(Boolean).join(' ');
      if (!spoken) {
        return { ok: false, status: 400, body: { error: 'invalid_payload' } };
      }
      if (Array.from(spoken).length > 1000) {
        return { ok: false, status: 400, body: { error: 'text_too_long', maxChars: 1000 } };
      }
      if (spoken.includes('panne')) {
        return delay(600).then(() => ({ ok: false, status: 502, body: { error: 'speech_failed' } }));
      }
      const job = { id: 'j' + nextJob++, status: 'pending', title: null, text: body.caption || null, authorName: body.anonymous ? null : 'Quentin', durationSec: Math.max(1, Math.round(spoken.length / 15)), kind: 'audio', origin: 'direct' };
      return delay(600).then(() => {
        queue.pending.push(job);
        queueHint();
        return ok({ queued: true, jobId: job.id, durationSec: job.durationSec });
      });
    }
    if (path === '/overlay/media-board/compose' && method === 'POST') {
      const body = payload.body || {};
      requests.push({ method, path, body });
      const clips = Array.isArray(body.recipe && body.recipe.clips) ? body.recipe.clips : [];
      if (!clips.length) {
        return { ok: false, status: 400, body: { error: 'invalid_payload', message: 'Le montage ne contient aucun clip.' } };
      }
      const firstToken = Array.isArray(body.sources) ? String(body.sources[0] || '') : '';
      const first = firstToken.startsWith('upload:')
        ? montageSources.get(firstToken.slice('upload:'.length)) || null
        : items.find((item) => item.id === firstToken) || null;
      const duration = clips.reduce(
        (longest, clip) => Math.max(longest, (Number(clip.startSec) || 0) + ((Number(clip.outSec) || 0) - (Number(clip.inSec) || 0)) / (Number(clip.speed) || 1)),
        0,
      );
      // The client sends no output kind: like the server, a visible clip on
      // the video track makes a video, anything else an audio.
      const kind = clips.some((clip) => clip.track === 'video' && !clip.hidden) ? 'video' : 'audio';
      return acceptIngestion({
        guildId: payload.guildId,
        name: 'montage',
        title: body.title || 'Montage',
        contentType: kind + '/x',
        received: first && first.media ? first.media.sizeBytes : 0,
        mediaUrl: first ? first.mediaUrl : null,
        durationSec: Math.max(1, Math.ceil(duration)),
      });
    }
    if (path === '/overlay/media-board/ingestions' && method === 'GET') {
      return ok({ items: ingestionList(payload.guildId) });
    }
    const editPath = /^\/overlay\/media-board\/items\/([^/?]+)\/edit$/.exec(path);
    if (editPath && method === 'POST') {
      const source = items.find((candidate) => candidate.id === decodeURIComponent(editPath[1]));
      const body = payload.body || {};
      requests.push({ method, path, body });
      if (!source) {
        return { ok: false, status: 404, body: { error: 'item_not_found' } };
      }
      if (!body.recipe || typeof body.recipe !== 'object') {
        return { ok: false, status: 400, body: { error: 'invalid_payload', message: 'recipe is required' } };
      }
      const output = body.recipe.output || 'same';
      const kind = output === 'audio' ? 'audio' : output === 'gif' ? 'image' : source.media.kind;
      const kept = (body.recipe.segments || [[0, source.media.durationSec || 0]]).reduce((total, range) => total + (range[1] - range[0]), 0);
      const durationSec = kind === 'image' ? null : Math.max(1, Math.ceil(kept / (body.recipe.speed || 1)));
      return acceptIngestion({ guildId: payload.guildId, name: String(body.title || ''), title: body.title, message: source.message, contentType: kind + '/x', received: source.media.sizeBytes, replaceItemId: body.replace ? source.id : null, mediaUrl: source.mediaUrl, durationSec });
    }
    const favoritePath = /^\/overlay\/media-board\/items\/([^/?]+)\/(favorite|artwork)$/.exec(path);
    if (favoritePath) {
      const entry = items.find((candidate) => candidate.id === decodeURIComponent(favoritePath[1]));
      if (!entry) {
        return { ok: false, status: 404, body: { error: 'item_not_found' } };
      }
      if (favoritePath[2] === 'favorite' && method === 'PUT') {
        entry.favorite = Boolean(payload.body && payload.body.favorite);
        return ok({ itemId: entry.id, favorite: entry.favorite });
      }
      if (favoritePath[2] === 'artwork' && method === 'DELETE') {
        entry.artwork = null;
        boardChanged(payload.guildId, 'updated', entry.id);
        return ok({ itemId: entry.id });
      }
    }
    const coverPath = /^\/overlay\/media-board\/items\/([^/?]+)\/cover$/.exec(path);
    if (coverPath && method === 'POST') {
      const itemId = decodeURIComponent(coverPath[1]);
      const entry = items.find((candidate) => candidate.id === itemId);
      if (!entry) {
        return { ok: false, status: 404, body: { error: 'item_not_found' } };
      }
      if (entry.media.kind !== 'video') {
        return {
          ok: false,
          status: 400,
          body: { error: 'invalid_payload', message: 'only a video can take its picture from a frame' },
        };
      }
      // The server rewrites the same picture: its version is what changes, so
      // the card fetches the image again.
      const picture = entry.thumbnail || {
        url: new URL('./fixtures/media-1.jpg', location.href).href,
        width: 640,
        height: 360,
      };
      entry.thumbnail = { ...picture, version: (Number(picture.version) || 0) + 1 };
      requests.push({ method: 'POST', path: `/overlay/media-board/items/${itemId}/cover`, payload });
      boardChanged(payload.guildId, 'updated', itemId);
      return ok({ cover: { width: entry.thumbnail.width, height: entry.thumbnail.height, mime: 'image/jpeg' } });
    }
    const itemPath = /^\/overlay\/media-board\/items\/([^/?]+)$/.exec(path);
    if (itemPath && (method === 'PATCH' || method === 'DELETE')) {
      const itemId = decodeURIComponent(itemPath[1]);
      const index = items.findIndex((entry) => entry.id === itemId);
      if (index === -1) {
        return { ok: false, status: 404, body: { error: 'not_found' } };
      }
      if (method === 'DELETE') {
        items.splice(index, 1);
      } else {
        // Like the server: an absent field is kept, an empty one is cleared.
        const patch = payload.body || {};
        for (const field of ['title', 'message']) {
          if (field in patch) {
            items[index][field] = (typeof patch[field] === 'string' && patch[field].trim()) || null;
          }
        }
        if (payload.body && typeof payload.body.artworkOnOverlay === 'boolean') {
          items[index].artworkOnOverlay = payload.body.artworkOnOverlay;
        }
        if (payload.body && 'displayDurationSec' in payload.body) {
          const seconds = payload.body.displayDurationSec;
          const valid = seconds === null || (Number.isInteger(seconds) && seconds >= 1 && seconds <= 600);
          if (!valid || (seconds !== null && items[index].media.kind !== 'image')) {
            return { ok: false, status: 400, body: { error: 'invalid_payload' } };
          }
          items[index].displayDurationSec = seconds;
        }
        if (payload.body && 'displayScalePercent' in payload.body) {
          const percent = payload.body.displayScalePercent;
          // Like the server: every kind takes a scale, only an image takes a
          // chosen display time.
          const valid = percent === null || (Number.isInteger(percent) && percent >= 10 && percent <= 1000);
          if (!valid) {
            return { ok: false, status: 400, body: { error: 'invalid_payload' } };
          }
          items[index].displayScalePercent = percent;
        }
        if (payload.body && 'startOffsetSec' in payload.body) {
          const seconds = payload.body.startOffsetSec;
          const kind = items[index].media.kind;
          const duration = items[index].media.durationSec;
          const valid = seconds === null
            || (typeof seconds === 'number'
              && Number.isFinite(seconds)
              && seconds >= 0
              && (kind === 'audio' || kind === 'video')
              && (typeof duration !== 'number' || seconds < duration));
          if (!valid) {
            return { ok: false, status: 400, body: { error: 'invalid_payload' } };
          }
          items[index].startOffsetSec = seconds === null ? null : Math.round(seconds * 100) / 100;
        }
      }
      boardChanged(payload.guildId, method === 'DELETE' ? 'deleted' : 'updated', itemId);
      return ok(method === 'DELETE' ? { deleted: true } : { updated: true, item: items[index] });
    }
    if (path === '/overlay/profile/discord-link' && method === 'POST') {
      const code = String((payload.body && payload.body.code) || '').replace(/-/g, '').toUpperCase();
      if (code !== 'K7QXM2PD') {
        return { ok: false, status: 404, body: { error: 'pairing_code_invalid_or_expired' } };
      }
      memberProfile.discordLinked = true;
      return ok({ linked: true, promoted: false, member: memberProfile });
    }
    if (path === '/overlay/profile' && method === 'PATCH') {
      const body = payload.body || {};
      if (body.useDiscord) {
        if (!memberProfile.discordLinked) {
          return { ok: false, status: 409, body: { error: 'discord_not_linked' } };
        }
        Object.assign(memberProfile, discordProfile, { profileSource: 'discord' });
      }
      // Missing key keeps the value; an explicit null removes it.
      if (!body.useDiscord && 'displayName' in body) {
        memberProfile.displayName = body.displayName === null ? null : String(body.displayName);
      }
      if (!body.useDiscord && 'avatar' in body) {
        memberProfile.avatar = body.avatar === null ? null : String(body.avatar);
      }
      if (!body.useDiscord) {
        memberProfile.profileSource = 'custom';
      }
      const self = members.find((member) => member.id === 'm-111');
      if (self) {
        Object.assign(self, { displayName: memberProfile.displayName, avatar: memberProfile.avatar });
      }
      const member = { id: 'm-111', ...memberProfile, role };
      return ok(body.useDiscord ? { updated: true, synced: true, member } : { updated: true, member });
    }
    if (path === '/overlay/admin/settings' && method === 'PATCH') {
      const body = payload.body || {};
      if (!body || typeof body !== 'object') {
        return { ok: false, status: 400, body: { error: 'invalid_payload' } };
      }
      if ('name' in body) {
        const next = String(body.name || '').trim();
        if (!next) {
          return { ok: false, status: 400, body: { error: 'invalid_name' } };
        }
        guildName = next;
        const active = guilds.guilds.find((guild) => guild.membership.guildId === '111');
        if (active) {
          active.membership.guildName = next;
        }
      }
      if ('defaultMediaTime' in body) {
        guildSettings.defaultMediaTime = body.defaultMediaTime === null ? null : Math.max(0, Number(body.defaultMediaTime) || 0);
      }
      if ('maxMediaTime' in body) {
        guildSettings.maxMediaTime = body.maxMediaTime === null ? null : Math.max(0, Number(body.maxMediaTime) || 0);
      }
      if ('displayMediaFull' in body) {
        guildSettings.displayMediaFull = Boolean(body.displayMediaFull);
      }
      if ('guestsCanViewBoard' in body) {
        guestsCanViewBoard = Boolean(body.guestsCanViewBoard);
      }
      if ('boardQuotaMb' in body) {
        const quota = body.boardQuotaMb;
        if (quota === null || quota === '') {
          boardQuotaMb = null;
        } else if (typeof quota === 'number' && Number.isInteger(quota) && quota > 0) {
          if (quota > SERVER_BOARD_MAX_BYTES / (1024 * 1024)) {
            return { ok: false, status: 400, body: { error: 'invalid_board_quota' } };
          }
          boardQuotaMb = quota;
        } else {
          return { ok: false, status: 400, body: { error: 'invalid_payload' } };
        }
      }
      return ok({
        updated: true,
        guild: {
          id: '111',
          name: guildName,
          guestsCanViewBoard,
          settings: { ...guildSettings },
          boardQuotaMb,
        },
      });
    }
    if (path === '/overlay/admin/media-board/clear' && method === 'POST') {
      const body = payload.body || {};
      if (body.confirm !== guildName) {
        return { ok: false, status: 400, body: { error: 'confirmation_mismatch' } };
      }
      let releasedPlayingJobs = 0;
      if (queue.playing) {
        releasedPlayingJobs = 1;
        queueHistory.unshift({
          id: queue.playing.id,
          status: 'done',
          title: queue.playing.title,
          sourceTitle: queue.playing.sourceTitle || null,
          text: queue.playing.text,
          authorName: queue.playing.authorName,
          durationSec: queue.playing.durationSec,
          kind: queue.playing.kind,
          origin: queue.playing.origin || null,
          mediaAssetId: queue.playing.mediaAssetId || null,
          media: queue.playing.media || null,
          finishedAt: new Date().toISOString(),
        });
        queue.playing = null;
      }
      queue.pending = [];
      const removed = items.splice(0, items.length).length;
      boardChanged('111', 'deleted', null);
      return ok({
        guildId: '111',
        stop: { releasedPlayingJobs, broadcast: 0 },
        deleted: { mediaBoardItems: removed, orphanMediaAssets: removed, orphanMediaFileDeleteErrors: 0 },
      });
    }
    if (path.startsWith('/overlay/admin/audit') && method === 'GET') {
      const rawLimit = new URLSearchParams(path.split('?')[1] || '').get('limit');
      const parsed = rawLimit === null ? 50 : Number(rawLimit);
      const limit = Number.isFinite(parsed) ? Math.min(200, Math.max(1, Math.trunc(parsed))) : 50;
      const entries = auditEntries.slice(0, limit);
      return ok({ count: entries.length, items: entries });
    }
    if (path.startsWith('/overlay/queue/history') && method === 'GET') {
      const rawLimit = new URLSearchParams(path.split('?')[1] || '').get('limit');
      const parsed = rawLimit === null ? 30 : Number(rawLimit);
      const limit = Number.isFinite(parsed) ? Math.min(100, Math.max(1, Math.trunc(parsed))) : 30;
      const entries = queueHistory.slice(0, limit);
      return ok({ count: entries.length, items: entries });
    }
    // `POST /overlay/queue/{jobId}/board` : « Ajouter au board » de l'historique.
    const jobToBoard = /^\/overlay\/queue\/([^/?]+)\/board$/.exec(path);
    if (jobToBoard && method === 'POST') {
      const jobId = decodeURIComponent(jobToBoard[1]);
      const job = queueHistory.concat(queue.pending).find((candidate) => candidate.id === jobId);
      if (!job) {
        return { ok: false, status: 404, body: { error: 'job_not_found' } };
      }
      if (!job.media || job.media.ready !== true) {
        return { ok: false, status: 409, body: { error: 'media_unavailable' } };
      }
      if (job.origin === 'board') {
        return ok({ added: false, itemId: 'item-0' });
      }
      const item = createItem({ contentType: job.media.mime, title: job.sourceTitle, received: job.media.sizeBytes });
      // Same media played again: every row of that asset now comes from the board.
      for (const entry of queueHistory.concat(queue.pending)) {
        if (entry.media && entry.media.id === job.media.id) {
          entry.origin = 'board';
          entry.title = item.title;
        }
      }
      boardChanged('111', 'added', item.id);
      return ok({ added: true, itemId: item.id });
    }
    if (path === '/overlay/guild') {
      // Like the shell: the info of the *active* guild (name and overlay count
      // change with it), not always the first one.
      const active = guilds.guilds.find((guild) => guild.membership.guildId === guilds.activeGuildId);
      if (!active) {
        return { ok: false, status: 404, body: { error: 'unknown_guild' } };
      }
      const activeId = active.membership.guildId;
      const effectiveDefault = guildSettings.defaultMediaTime ?? 5;
      return ok({
        guild: {
          id: activeId,
          name: active.membership.guildName,
          standalone: true,
          discordGuildId: null,
          guestsCanViewBoard,
          settings: {
            defaultMediaTime: guildSettings.defaultMediaTime,
            maxMediaTime: guildSettings.maxMediaTime,
            displayMediaFull: guildSettings.displayMediaFull,
            effective: { defaultMediaTime: effectiveDefault, maxMediaTime: guildSettings.maxMediaTime },
          },
          mediaBoard: mediaBoardPayload(),
          playback: { done: 12, failed: 1, pending: queue.pending.length, busyUntil: null },
          connectedCount: CONNECTED_COUNTS[activeId] || 1,
        },
        member: { id: 'm-' + activeId, ...memberProfile, role },
        permissions,
      });
    }
    const boardItemGet = /^\/overlay\/media-board\/items\/([^/?]+)$/.exec(path);
    if (boardItemGet && method === 'GET') {
      const itemId = decodeURIComponent(boardItemGet[1]);
      const entry = items.find((candidate) => candidate.id === itemId);
      if (!entry) {
        return { ok: false, status: 404, body: { error: 'item_not_found' } };
      }
      if (entry.longSigned) {
        entry.mediaUrl = signLong(entry.mediaUrl);
      }
      return ok({ item: entry });
    }
    if (path.startsWith('/overlay/media-board/items') && method === 'GET') {
      const query = new URLSearchParams(path.split('?')[1] || '');
      const rawLimit = query.get('limit');
      const parsedLimit = rawLimit === null ? 50 : Number(rawLimit);
      const limit = Number.isFinite(parsedLimit) ? Math.min(200, Math.max(1, Math.trunc(parsedLimit))) : 50;
      const cursor = query.get('cursor');
      let start = 0;
      if (cursor) {
        try {
          start = Number(atob(cursor));
        } catch {
          return { ok: false, status: 400, body: { error: 'invalid_cursor' } };
        }
        if (!Number.isInteger(start) || start < 0) {
          return { ok: false, status: 400, body: { error: 'invalid_cursor' } };
        }
      }
      const page = items.slice(start, start + limit);
      const next = start + page.length;
      return ok({
        items: page.slice(),
        nextCursor: next < items.length ? btoa(String(next)) : null,
        // The total is the board size, only known on the first page.
        total: start === 0 ? items.length : null,
        limit,
      });
    }
    if (path === '/overlay/queue' && method === 'GET') {
      return ok(JSON.parse(JSON.stringify(queue)));
    }
    if (path === '/overlay/admin/members') {
      return ok({ count: members.length, items: members });
    }
    if (path === '/overlay/devices' && method === 'GET') {
      return ok(JSON.parse(JSON.stringify({ count: personalDevices.length, items: personalDevices })));
    }
    const personalDevicePath = /^\/overlay\/devices\/(overlay|ingest)\/([^/?]+)$/.exec(path);
    if (personalDevicePath && method === 'DELETE') {
      const kind = personalDevicePath[1];
      const id = decodeURIComponent(personalDevicePath[2]);
      const entry = personalDevices.find((candidate) => candidate.id === id && (kind === 'overlay' ? candidate.kind === 'overlay' : candidate.kind !== 'overlay'));
      if (!entry) {
        return { ok: false, status: 404, body: { error: 'device_not_found' } };
      }
      if (entry.isSelf) {
        return { ok: false, status: 409, body: { error: 'cannot_revoke_self' } };
      }
      personalDevices.splice(personalDevices.indexOf(entry), 1);
      return ok({ found: true, revoked: true });
    }
    if (path === '/overlay/admin/devices' && method === 'GET') {
      return ok(JSON.parse(JSON.stringify({ count: devices.length, items: devices })));
    }
    const devicePath = /^\/overlay\/admin\/devices\/([^/?]+)(\/guild-settings)?$/.exec(path);
    if (devicePath) {
      const entry = devices.find((candidate) => candidate.id === decodeURIComponent(devicePath[1]));
      if (!entry) {
        return { ok: false, status: 404, body: { error: 'device_not_found' } };
      }
      if (devicePath[2] === '/guild-settings' && method === 'PATCH') {
        const body = payload.body || {};
        const fields = ['volume', 'mediaMuted', 'paused'];
        if (!fields.some((field) => field in body)) {
          return { ok: false, status: 400, body: { error: 'invalid_payload' } };
        }
        if ('volume' in body && (typeof body.volume !== 'number' || !Number.isFinite(body.volume) || body.volume < 0 || body.volume > 1)) {
          return { ok: false, status: 400, body: { error: 'invalid_payload' } };
        }
        if ('mediaMuted' in body && typeof body.mediaMuted !== 'boolean') {
          return { ok: false, status: 400, body: { error: 'invalid_payload' } };
        }
        if ('paused' in body && typeof body.paused !== 'boolean') {
          return { ok: false, status: 400, body: { error: 'invalid_payload' } };
        }
        entry.guildSettings = {
          volume: 'volume' in body ? body.volume : (entry.guildSettings || {}).volume ?? 1,
          mediaMuted: 'mediaMuted' in body ? body.mediaMuted : Boolean((entry.guildSettings || {}).mediaMuted),
          paused: 'paused' in body ? body.paused : Boolean((entry.guildSettings || {}).paused),
        };
        return ok({ delivered: entry.connected });
      }
      if (devicePath[2]) {
        return { ok: false, status: 404, body: { error: 'request_error' } };
      }
      if (method === 'DELETE') {
        if (entry.isSelf) {
          return { ok: false, status: 409, body: { error: 'cannot_revoke_self' } };
        }
        devices.splice(devices.indexOf(entry), 1);
        return ok({ found: true, revoked: true });
      }
      if (method === 'PATCH') {
        const body = payload.body || {};
        const hasLabel = 'label' in body;
        const hasMode = 'sessionMode' in body;
        if (!hasLabel && !hasMode) {
          return { ok: false, status: 400, body: { error: 'invalid_payload' } };
        }
        if (hasLabel) {
          if (typeof body.label !== 'string') {
            return { ok: false, status: 400, body: { error: 'invalid_payload' } };
          }
          const label = body.label.trim();
          if (!label || Array.from(label).length > 40) {
            return { ok: false, status: 400, body: { error: 'invalid_payload' } };
          }
          entry.label = label;
        }
        if (hasMode) {
          if (body.sessionMode !== 'normal' && body.sessionMode !== 'invite_read_only') {
            return { ok: false, status: 400, body: { error: 'invalid_payload' } };
          }
          entry.sessionMode = body.sessionMode;
        }
        return ok(entry);
      }
    }
    if (path === '/overlay/admin/device-codes' && method === 'POST') {
      const memberId = payload.body && payload.body.memberId;
      const member = members.find((candidate) => candidate.id === memberId);
      if (!member) {
        return { ok: false, status: 404, body: { error: 'member_not_found' } };
      }
      const suffix = String(nextDeviceCode++).padStart(5, '0');
      const at = new Date().toISOString();
      return ok({
        created: true,
        invite: { code: `D3V${suffix}`, role: member.role, memberId: member.id, maxUses: 1, useCount: 0, createdByMemberId: 'm-111', expiresAt: new Date(Date.now() + 10 * 60000).toISOString(), revokedAt: null, createdAt: at, isActive: true },
      });
    }
    if (path === '/overlay/admin/invites' && method === 'GET') {
      return ok({ count: invites.length, items: invites });
    }
    if (path === '/overlay/device-code') {
      return ok({ created: true, invite: { code: 'D3V1C3AB' } });
    }
    // Pairing code of the browser extension and of the Android app.
    // `?http-server` answers with a plain http address, which the Android app refuses.
    if (path === '/overlay/ingest-code' && method === 'POST') {
      const plain = new URLSearchParams(location.search).has('http-server');
      return ok({
        code: 'K7QXM2PD',
        expiresAt: new Date(Date.now() + 10 * 60000).toISOString(),
        apiBaseUrl: plain ? 'http://127.0.0.1:8099' : 'https://livechat.example.org',
      });
    }
    if (path === '/overlay/admin/pairing-codes' && method === 'GET') {
      const items = pairingCodes.map(pairingCodePayload);
      return ok({ count: items.length, items });
    }
    const pairingCodeRevoke = /^\/overlay\/admin\/pairing-codes\/([^/?]+)\/revoke$/.exec(path);
    if (pairingCodeRevoke && method === 'POST') {
      const code = decodeURIComponent(pairingCodeRevoke[1]);
      const entry = pairingCodes.find((candidate) => candidate.code === code);
      if (!entry) {
        return { ok: false, status: 404, body: { error: 'pairing_code_not_found' } };
      }
      const revoked = pairingCodeActive(entry);
      if (revoked) {
        const at = new Date().toISOString();
        entry.usedAt = at;
        entry.expiresAt = at;
      }
      return ok({ revoked });
    }
    if (path === '/overlay/admin/pairing-codes/expired' && method === 'DELETE') {
      let deleted = 0;
      for (let index = pairingCodes.length - 1; index >= 0; index -= 1) {
        if (!pairingCodeActive(pairingCodes[index])) {
          pairingCodes.splice(index, 1);
          deleted += 1;
        }
      }
      return ok({ deleted });
    }
    return ok({ created: true, updated: true, removed: true, deleted: true, invite: invites[0] });
  }

  // Events: `listen` registers a callback id, `__mock.emit` calls it.
  const callbacks = new Map();
  const listeners = new Map();
  let nextCallback = 1;
  function emit(event, payload) {
    for (const id of listeners.get(event) || []) {
      const callback = callbacks.get(id);
      if (callback) {
        callback({ event, payload });
      }
    }
  }
  const queueHint = () => setTimeout(() => emit('overlay://queue-hint', { guildId: '111' }), 150);

  let nextJob = 10;
  function trigger(itemId) {
    const item = items.find((entry) => entry.id === itemId);
    if (!item) {
      return { ok: false, reason: 'item_not_found' };
    }
    if (item.title === 'Sad violin') {
      return { ok: false, reason: 'media_not_ready' };
    }
    if (item.media.kind === 'live' && item.title === 'Twitch du soir') {
      return { ok: false, reason: 'live_offline', message: 'Ce direct n’est pas en cours : rien n’a été joué.' };
    }
    const job = { id: 'j' + nextJob++, title: item.title, sourceTitle: null, text: item.message, authorName: 'Quentin', durationSec: item.media.durationSec || 8, kind: item.media.kind, origin: 'board', mediaAssetId: item.mediaAssetId, media: item.media };
    queueHint();
    if (!queue.playing) {
      const at = new Date().toISOString();
      queue.playing = Object.assign(job, { status: 'playing', startedAt: at, submittedAt: at });
      return { ok: true, outcome: 'playing', jobId: job.id };
    }
    queue.pending.push(Object.assign(job, { status: 'pending' }));
    return { ok: true, outcome: 'queued', position: queue.pending.length, jobId: job.id };
  }
  // Shared pause (`media_board_pause`): the server freezes every overlay and
  // shifts `startedAt` by the paused duration on resume. The mock does the
  // same so the board's queue bar can be exercised from its own button.
  const pauseStartedAt = new Map();
  function liftPause(guildId, entry) {
    pauseStartedAt.delete(guildId);
    entry.connection.paused = false;
    delete entry.connection.pausedJobId;
    delete entry.connection.pausedRemainingMs;
  }
  function setGuildPause(guildId, paused) {
    const entry = guilds.guilds.find((guild) => guild.membership.guildId === guildId);
    if (!entry) {
      return { ok: false, reason: 'no_active_guild' };
    }
    if (paused) {
      if (!queue.playing) {
        return { ok: false, reason: 'nothing_playing' };
      }
      if (entry.connection.paused) {
        return { ok: true };
      }
      const started = new Date(queue.playing.startedAt).getTime();
      const remaining = Number(queue.playing.durationSec) * 1000 - (Date.now() - started);
      entry.connection.paused = true;
      entry.connection.pausedJobId = queue.playing.id;
      entry.connection.pausedRemainingMs = Math.max(0, Math.round(remaining));
      pauseStartedAt.set(guildId, Date.now());
    } else {
      const pausedAt = pauseStartedAt.get(guildId);
      if (pausedAt && queue.playing) {
        queue.playing.startedAt = new Date(new Date(queue.playing.startedAt).getTime() + (Date.now() - pausedAt)).toISOString();
      }
      liftPause(guildId, entry);
    }
    emit('overlay://guilds', guildsCopy());
    return { ok: true };
  }

  // Shared seek (`media_board_seek`): the real server moves `started_at` in the
  // database, so a late `loadQueue` sees the new position. The mock does the
  // same; during a pause it anchors `startedAt` on the pause start, because the
  // resume adds the paused duration back to it.
  function seekPlaying(guildId, target) {
    const entry = guilds.guilds.find((guild) => guild.membership.guildId === guildId);
    if (!entry) {
      return { ok: false, reason: 'no_active_guild' };
    }
    if (!queue.playing) {
      return { ok: false, reason: 'nothing_playing' };
    }
    if (queue.playing.kind !== 'video' && queue.playing.kind !== 'audio') {
      return { ok: false, reason: 'not_seekable' };
    }
    const durationMs = Math.max(1, Number(queue.playing.durationSec) || 1) * 1000;
    const pausedAt = entry.connection.paused ? pauseStartedAt.get(guildId) : null;
    const currentMs = pausedAt
      ? durationMs - Number(entry.connection.pausedRemainingMs || 0)
      : Math.max(0, Date.now() - new Date(queue.playing.startedAt).getTime());
    const requested = Number.isFinite(target.deltaSec)
      ? currentMs + target.deltaSec * 1000
      : target.positionRatio * durationMs;
    const targetMs = Math.min(Math.max(0, Math.round(requested)), Math.max(0, durationMs - 1000));
    queue.playing.startedAt = new Date((pausedAt || Date.now()) - targetMs).toISOString();
    if (pausedAt) {
      entry.connection.pausedRemainingMs = durationMs - targetMs;
      emit('overlay://guilds', guildsCopy());
    }
    return { ok: true };
  }

  // Job stopped on this device only (`media_board_stop_local`).
  let locallyStoppedJobId = null;
  function finishPlaying() {
    if (queue.playing) {
      queueHistory.unshift({
        id: queue.playing.id,
        status: 'done',
        title: queue.playing.title,
        sourceTitle: queue.playing.sourceTitle || null,
        text: queue.playing.text,
        authorName: queue.playing.authorName,
        durationSec: queue.playing.durationSec,
        kind: queue.playing.kind,
        origin: queue.playing.origin || null,
        mediaAssetId: queue.playing.mediaAssetId || null,
        media: queue.playing.media || null,
        finishedAt: new Date().toISOString(),
      });
    }
    // Like the shell: the pause of a job ends with it.
    for (const entry of guilds.guilds) {
      if (entry.connection.paused) {
        liftPause(entry.membership.guildId, entry);
        emit('overlay://guilds', guildsCopy());
      }
    }
    queue.playing = queue.pending.shift() || null;
    if (queue.playing) {
      Object.assign(queue.playing, { status: 'playing', startedAt: new Date().toISOString() });
    }
    queueHint();
  }

  // Local file uploads: chunks are counted, finish answers like the server.
  const uploads = new Map();
  // Files uploaded only for a montage: never added to `items`.
  const montageSources = new Map();
  let nextUpload = 1;
  const delay = (ms, value) => new Promise((resolve) => setTimeout(() => resolve(value), ms));

  // Background ingestions, as the server keeps them: 202 at once, then the
  // result over the WebSocket of the requesting device only.
  const ingestions = new Map();
  let nextIngestion = 1;
  let nextItem = items.length;
  // The engine syncs its sounds on every board change and says what it holds.
  function boardChanged(guildId, change, itemId) {
    setTimeout(() => {
      emit('overlay://board-changed', { guildId: guildId || '111', change, itemId });
      emit('overlay://soundboard-cache', soundboardCache());
    }, 50);
  }

  // `?longmedia=<url>` and `?longsound=<url>` : the first video card (« Chat
  // qui tombe ») and the first sound card (« Vine boom ») play that media, a
  // long recording served on the side (never committed), lasting
  // `?longduration=<seconds>`. `?longexpiry=<seconds>` signs their URL like
  // the server, with an `exp` that many seconds ahead, signed again on every
  // read of the item: a server on the side that refuses an expired `exp`
  // shows what the editor does once its URL has expired.
  const longExpiry = Number(new URLSearchParams(location.search).get('longexpiry')) || 0;
  function signLong(url) {
    const signed = new URL(url);
    signed.searchParams.set('exp', String(Math.floor(Date.now() / 1000) + longExpiry));
    return signed.href;
  }
  {
    const params = new URLSearchParams(location.search);
    const longDuration = Number(params.get('longduration')) || null;
    for (const [param, index, mime] of [['longmedia', 0, 'video/mp4'], ['longsound', 2, 'audio/mp4']]) {
      const url = params.get(param);
      if (url) {
        items[index].mediaUrl = new URL(url, location.href).href;
        items[index].media = { ...items[index].media, mime, durationSec: longDuration ?? items[index].media.durationSec };
        if (longExpiry) {
          items[index].mediaUrl = signLong(items[index].mediaUrl);
          items[index].longSigned = true;
        }
      }
    }
  }

  // `?importing` : the first card is a media still being imported, as the
  // server shows a progressive import: its card is on the board with
  // `processing: true` and its file is refused (404) until it is ready.
  // `?importing=<seconds>` gets it ready after that delay (15 s by default);
  // `__mock.finishImport()` gets it ready now, `__mock.failImport()` makes the
  // import fail (the server then removes the card); `failImport({ keep: true })`
  // is the failed import of a replaced media: the card stays, `failed: true`.
  let importing = null;
  function finishImport() {
    if (!importing) {
      return;
    }
    clearTimeout(importing.timer);
    importing.item.processing = false;
    importing.item.mediaUrl = importing.mediaUrl;
    boardChanged(importing.item.guildId, 'updated', importing.item.id);
    importing = null;
  }
  function failImport({ keep = false } = {}) {
    if (!importing) {
      return;
    }
    clearTimeout(importing.timer);
    if (keep) {
      importing.item.processing = false;
      importing.item.failed = true;
      boardChanged(importing.item.guildId, 'updated', importing.item.id);
      importing = null;
      return;
    }
    const index = items.indexOf(importing.item);
    if (index >= 0) {
      items.splice(index, 1);
    }
    boardChanged(importing.item.guildId, 'deleted', importing.item.id);
    importing = null;
  }
  {
    const param = new URLSearchParams(location.search).get('importing');
    if (param !== null) {
      const item = items[0];
      importing = { item, mediaUrl: item.mediaUrl, timer: null };
      item.processing = true;
      item.mediaUrl = new URL('./fixtures/not-ready/' + item.mediaAssetId, location.href).href;
      importing.timer = setTimeout(finishImport, (Number(param) > 0 ? Number(param) : 15) * 1000);
    }
  }
  function ingestionList(guildId) {
    return Array.from(ingestions.values())
      .filter((entry) => entry.guildId === (guildId || '111'))
      .map(({ ingestionId, status, created, itemId, jobId, error }) => ({ ingestionId, status, created, itemId, jobId, error }));
  }
  function createItem(source) {
    const index = nextItem++;
    const kind = String(source.contentType || '').split('/')[0];
    const item = {
      id: 'item-' + index,
      guildId: source.guildId || '111',
      mediaAssetId: 'a' + index,
      mediaUrl: svg(index),
      mediaUrlExpiresAt: Date.now() + 3600000,
      title: source.title || null,
      message: source.message || null,
      createdByName: 'Quentin',
      createdByMemberId: 'm-111',
      canEdit: true,
      createdAt: new Date().toISOString(),
      media: { id: 'a' + index, kind: ['video', 'image', 'audio'].includes(kind) ? kind : 'video', mime: source.contentType || 'x', durationSec: kind === 'image' ? null : 6, width: 1280, height: 720, isVertical: false, sizeBytes: source.received, sourceUrl: null, edited: false },
      displayDurationSec: null,
      displayScalePercent: null,
      startOffsetSec: null,
    };
    items.unshift(item);
    return item;
  }
  // The result reaches the board only while the guild's WebSocket is up;
  // otherwise the board must find it with GET /overlay/media-board/ingestions.
  function completeIngestion(ingestion, source) {
    if (!ingestions.has(ingestion.ingestionId)) {
      return; // Lost by a simulated server restart.
    }
    const name = source.name.toLowerCase();
    if (name.includes('fail')) {
      Object.assign(ingestion, { status: 'failed', error: { code: 'media_ingestion_failed', message: 'la vidéo dépasse la durée maximale de 120 s' } });
    } else if (source.playOnce) {
      // Like the server: the ready media becomes a playback job, no board
      // item and no `board.changed`. The chosen display time only applies to
      // an image; a video or an audio keeps its own length.
      const kind = String(source.contentType || '').split('/')[0];
      const mediaKind = ['video', 'image', 'audio'].includes(kind) ? kind : 'video';
      const durationSec = kind === 'image' ? source.displayDurationSec || 8 : 6;
      const job = {
        id: 'j' + nextJob++,
        title: null,
        sourceTitle: source.title || null,
        text: source.message || null,
        authorName: 'Quentin',
        durationSec,
        kind: mediaKind,
        origin: 'once',
        mediaAssetId: 'a' + nextJob,
        media: {
          id: 'a' + nextJob,
          kind: mediaKind,
          mime: source.contentType || 'video/mp4',
          durationSec,
          width: 1280,
          height: 720,
          isVertical: false,
          sizeBytes: source.received || null,
          sourceUrl: source.url || (name.startsWith('http') ? source.name : null),
        },
        status: 'pending',
      };
      queueHint();
      if (!queue.playing) {
        const at = new Date().toISOString();
        queue.playing = Object.assign(job, { status: 'playing', startedAt: at, submittedAt: at });
      } else {
        queue.pending.push(job);
      }
      Object.assign(ingestion, { status: 'ready', created: false, jobId: job.id });
    } else if (name.includes('dup')) {
      Object.assign(ingestion, { status: 'ready', created: false, itemId: items[0] ? items[0].id : 'item-0' });
    } else if (source.replaceItemId) {
      // An edit replacing its original: the item keeps its id, the media changes.
      const item = items.find((candidate) => candidate.id === source.replaceItemId);
      if (item) {
        const assetId = 'a' + nextItem++;
        item.mediaAssetId = assetId;
        item.media = {
          ...item.media,
          id: assetId,
          durationSec: source.durationSec === undefined ? item.media.durationSec : source.durationSec,
          sizeBytes: source.received || item.media.sizeBytes,
          // An edit keeps the imported URL but is a new content-addressed
          // media: importing that URL again adds the original as a second card.
          edited: Boolean(item.media.sourceUrl && /^https?:/i.test(item.media.sourceUrl)),
        };
        Object.assign(ingestion, { status: 'ready', created: false, itemId: item.id });
        boardChanged(ingestion.guildId, 'updated', item.id);
      } else {
        Object.assign(ingestion, { status: 'failed', error: { code: 'item_not_found' } });
      }
    } else if (source.refreshItemId) {
      // A cache bypass updates the existing card in place: same item, new
      // media file, `created: false` so the client can toast instead of
      // adding a second card.
      const item = items.find((candidate) => candidate.id === source.refreshItemId);
      if (item) {
        const index = nextItem++;
        item.mediaAssetId = 'a' + index;
        item.mediaUrl = svg(index);
        item.mediaUrlExpiresAt = Date.now() + 3600000;
        item.media = {
          ...item.media,
          id: 'a' + index,
          sourceUrl: source.url || item.media.sourceUrl,
          sizeBytes: source.received || item.media.sizeBytes,
          edited: item.media.edited === true,
        };
        Object.assign(ingestion, { status: 'ready', created: false, itemId: item.id });
        boardChanged(ingestion.guildId, 'updated', item.id);
      } else {
        Object.assign(ingestion, { status: 'failed', error: { code: 'item_not_found' } });
      }
    } else {
      const item = createItem(source);
      if (source.mediaUrl) {
        item.mediaUrl = source.mediaUrl;
      }
      if (source.durationSec !== undefined) {
        item.media.durationSec = source.durationSec;
      }
      Object.assign(ingestion, { status: 'ready', created: true, itemId: item.id });
      boardChanged(ingestion.guildId, 'added', item.id);
    }
    const guild = guilds.guilds.find((entry) => entry.membership.guildId === ingestion.guildId);
    if (guild && guild.connection.status === 'connected') {
      const { ingestionId, status, created, itemId, jobId, error } = ingestion;
      emit('overlay://media-ingestion', { guildId: ingestion.guildId, ingestionId, ok: status === 'ready', created, itemId, jobId, error });
    }
  }
  function acceptIngestion(source) {
    const name = source.name.toLowerCase();
    const ingestion = { ingestionId: 'ing-' + nextIngestion++, guildId: source.guildId || '111', status: 'processing' };
    ingestions.set(ingestion.ingestionId, ingestion);
    const accepted = { ok: true, status: 202, body: { ingestionId: ingestion.ingestionId } };
    if (name.includes('race')) {
      setTimeout(() => completeIngestion(ingestion, source), 0);
      return delay(400, accepted);
    }
    setTimeout(() => completeIngestion(ingestion, source), name.includes('slow') ? 20000 : 2500);
    return accepted;
  }
  // `displayDurationSec` only belongs to a play once. A link's kind is unknown
  // before the download, so the mock checks the bounds only, like the server;
  // the kind filter happens when the ingestion completes.
  function playOnceDisplayDuration(body) {
    const raw = body && body.displayDurationSec;
    if (raw === undefined || raw === null) {
      return { ok: true, value: null };
    }
    if (!body.playOnce) {
      return { ok: false, message: 'displayDurationSec is only allowed for a play once' };
    }
    if (!Number.isInteger(raw) || raw < 1 || raw > 600) {
      return { ok: false, message: 'displayDurationSec must be an integer between 1 and 600, or null' };
    }
    return { ok: true, value: raw };
  }
  function finishUpload(upload) {
    const name = String(upload.filename || '');
    const duration = playOnceDisplayDuration(upload);
    if (!duration.ok) {
      return { ok: false, status: 400, body: { error: 'invalid_payload', message: duration.message } };
    }
    if (name.toLowerCase().includes('big')) {
      return { ok: false, status: 413, body: { error: 'payload_too_large', maxBytes: 2048 * 1024 * 1024 } };
    }
    const mediaUrl = upload.parts && upload.parts.length
      ? URL.createObjectURL(new Blob(upload.parts, { type: upload.contentType || 'application/octet-stream' }))
      : null;
    if (upload.purpose === 'montage') {
      const sourceId = 'src-' + nextUpload++;
      montageSources.set(sourceId, { sourceId, guildId: upload.guildId, filename: name, mediaUrl });
      return { ok: true, status: 201, body: { sourceId } };
    }
    return acceptIngestion({ guildId: upload.guildId, name, title: upload.title, message: upload.playOnce ? upload.message : null, contentType: upload.contentType, received: upload.received, mediaUrl, replaceItemId: upload.replaceItemId || null, playOnce: Boolean(upload.playOnce), displayDurationSec: duration.value });
  }
  // The shell sends a fresh copy with every event, never the object the board
  // already holds: the board compares the old and new connection states.
  const guildsCopy = () => JSON.parse(JSON.stringify(guilds));
  function setConnection(guildId, status, label) {
    const guild = guilds.guilds.find((entry) => entry.membership.guildId === guildId);
    if (guild) {
      guild.connection.status = status;
      guild.statusLabel = label;
      emit('overlay://guilds', guildsCopy());
    }
  }
  function reconnect(guildId) {
    const id = guildId || '111';
    setConnection(id, 'reconnecting', 'reconnexion…');
    setTimeout(() => setConnection(id, 'connected', 'connecté'), 3000);
  }
  function restartServer() {
    for (const [id, entry] of ingestions) {
      if (entry.status === 'processing') {
        ingestions.delete(id);
      }
    }
    reconnect('111');
  }

  const removals = new URLSearchParams(location.search).has('removed')
    ? [{ guildId: '999', guildName: 'Ancienne guilde', reason: 'guild_deleted' }]
    : [];
  function removeGuild(guildId, reason) {
    const index = guilds.guilds.findIndex((guild) => guild.membership.guildId === guildId);
    const name = index >= 0 ? guilds.guilds[index].membership.guildName : null;
    if (index >= 0) {
      guilds.guilds.splice(index, 1);
    }
    if (guilds.activeGuildId === guildId) {
      guilds.activeGuildId = guilds.guilds.length ? guilds.guilds[0].membership.guildId : null;
      guilds.guilds.forEach((guild) => {
        guild.membership.active = guild.membership.guildId === guilds.activeGuildId;
      });
    }
    removals.push({ guildId, guildName: name, reason: reason || 'guild_deleted' });
    emit('overlay://guild-removed', removals[removals.length - 1]);
    emit('overlay://guilds', guildsCopy());
  }

  // What the overlay does on « Valider » (a zone) or « Annuler » (null).
  let placementGuildId = null;

  function finishPlacement(zone) {
    if (!settings.placing) {
      return null;
    }
    settings.placing = false;
    const guild = placementGuildId ? settings.guilds[placementGuildId] : null;
    placementGuildId = null;
    if (zone && guild) {
      guild.layout = { ...(guild.layout || settings.layout), zone: normalizeZone(zone) };
    } else if (zone) {
      settings.layout.zone = normalizeZone(zone);
    }
    emit('overlay://device-settings', settingsCopy());
    return null;
  }

  function openSettingsPage() {
    emit('overlay://navigate', { view: 'settings' });
  }

  // Mute closes the guild's socket in the shell: the overlay goes offline for
  // the server, and comes back through connecting → connected.
  function applyMuted(guildId, muted) {
    const self = members.find((member) => member.isSelf);
    if (muted) {
      setTimeout(() => {
        if (guildId === '111' && self) {
          self.connected = false;
          self.lastSeenAt = new Date().toISOString();
        }
        setConnection(guildId, 'disabled', 'désactivé');
      }, 50);
      return;
    }
    setTimeout(() => setConnection(guildId, 'connecting', 'connexion…'), 50);
    setTimeout(() => {
      if (guildId === '111' && self) {
        self.connected = true;
      }
      setConnection(guildId, 'connected', 'connecté');
    }, 400);
  }

  const requests = [];
  // Known file contents used by the add dialog E2E: `abc` is only in the
  // upload cache, `hello` is already on the board. Their digests are fixed
  // vectors, so the browser hashes a real File and the mock can answer.
  const CACHED_UPLOAD_SHA = 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad';
  const BOARDED_UPLOAD_SHA = '2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824';

  function startCachedUpload(payload) {
    const accepted = acceptIngestion({
      guildId: payload.guildId,
      name: payload.filename,
      title: payload.title,
      message: payload.playOnce ? payload.message : null,
      contentType: payload.contentType,
      received: 0,
      playOnce: Boolean(payload.playOnce),
      displayDurationSec: payload.displayDurationSec,
    });
    return accepted.body;
  }

  // A mono 16-bit WAV of `seconds`, its samples given by `sample(time)`.
  function wavFile(name, seconds, sample) {
    const rate = 22050;
    const count = Math.round(seconds * rate);
    const view = new DataView(new ArrayBuffer(44 + count * 2));
    const text = (offset, value) => {
      for (let index = 0; index < value.length; index += 1) {
        view.setUint8(offset + index, value.charCodeAt(index));
      }
    };
    text(0, 'RIFF');
    view.setUint32(4, 36 + count * 2, true);
    text(8, 'WAVE');
    text(12, 'fmt ');
    view.setUint32(16, 16, true);
    view.setUint16(20, 1, true);
    view.setUint16(22, 1, true);
    view.setUint32(24, rate, true);
    view.setUint32(28, rate * 2, true);
    view.setUint16(32, 2, true);
    view.setUint16(34, 16, true);
    text(36, 'data');
    view.setUint32(40, count * 2, true);
    for (let index = 0; index < count; index += 1) {
      const value = Math.max(-1, Math.min(1, sample(index / rate)));
      view.setInt16(44 + index * 2, Math.round(value * 32767), true);
    }
    return new File([view.buffer], name, { type: 'audio/wav' });
  }

  // A voice: syllables of a buzzing tone, during the given [from, to] spans.
  function voice(pitch, spans) {
    return (time) => {
      if (!spans.some(([from, to]) => time >= from && time < to)) {
        return 0;
      }
      const syllable = Math.max(0, Math.sin(Math.PI * ((time * 3.2) % 1)));
      const tone = Math.sin(2 * Math.PI * pitch * time) + 0.4 * Math.sin(4 * Math.PI * pitch * time);
      return 0.45 * syllable * tone;
    };
  }

  // `?multitrack` (or `__mock.openMultitrack()`): opens the editor on the three
  // tracks of one recording, as the recorder hands them over: the streamer's
  // microphone, the Discord call and the game.
  async function openMultitrack() {
    const { openMontageFromFiles } = await import('../web/app/views/editor/index.js');
    const files = [
      wavFile('micro.wav', 12, voice(150, [[0.4, 3.2], [5.5, 7.8], [10, 11.6]])),
      wavFile('discord.wav', 12, voice(230, [[3.4, 5.3], [8, 9.8]])),
      wavFile('jeu.wav', 11.5, (time) => {
        const pulse = 0.55 + 0.45 * Math.sin(2 * Math.PI * 0.5 * time);
        const chord = [220, 277.2, 329.6].reduce((sum, pitch) => sum + Math.sin(2 * Math.PI * pitch * time), 0) / 3;
        return 0.22 * pulse * chord;
      }),
    ];
    await openMontageFromFiles(files, { labels: ['Micro', 'Discord', 'Jeu'], title: 'Enregistrement du live' });
  }
  if (new URLSearchParams(location.search).has('multitrack')) {
    window.addEventListener('load', async () => {
      const { state } = await import('../web/app/core/state.js');
      for (let attempt = 0; attempt < 100 && !(state.info && state.info.permissions); attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
      await openMultitrack();
    });
  }

  // Replay recorder: three lanes heard (microphone, Discord, the game), saved
  // as the shell would, each file read once by index.
  const recorder = { nextId: 0, pending: null };
  function recorderStatus() {
    const { enabled, seconds } = settings.recorder;
    if (!enabled) {
      return { available: true, running: false, seconds: 0, lanes: [], memoryBytes: 0 };
    }
    const lanes = [
      { lane: 'A1', label: 'Micro' },
      { lane: 'A3', label: 'Discord' },
      { lane: 'A4', label: 'Jeu' },
    ];
    return { available: true, running: true, seconds, lanes, memoryBytes: seconds * 48_000 * 2 * 5 };
  }
  async function saveReplay() {
    if (!settings.recorder.enabled) {
      throw 'disabled';
    }
    const seconds = Math.min(settings.recorder.seconds, 12);
    const files = [
      ['A1', 'Micro', wavFile('A1-Micro.wav', seconds, voice(150, [[0.4, 3.2], [5.5, 7.8], [10, 11.6]]))],
      ['A3', 'Discord', wavFile('A3-Discord.wav', seconds, voice(230, [[3.4, 5.3], [8, 9.8]]))],
      ['A4', 'Jeu', wavFile('A4-Jeu.wav', seconds, (time) => 0.2 * Math.sin(2 * Math.PI * 220 * time) * (0.55 + 0.45 * Math.sin(Math.PI * time)))],
    ];
    recorder.nextId += 1;
    const buffers = await Promise.all(files.map(([, , file]) => file.arrayBuffer()));
    const info = {
      id: recorder.nextId,
      savedAtMs: Date.now(),
      tracks: files.map(([lane, label, file], index) => ({ lane, label, fileName: file.name, seconds, bytes: buffers[index].byteLength })),
    };
    recorder.pending = { info, buffers };
    emit('overlay://recorder-replay', info);
    return info;
  }

  // The « sauver le replay » shortcut: a save that fails is told to the board.
  function pressSaveReplay() {
    return saveReplay().catch((code) => emit('overlay://recorder-save-failed', { code }));
  }

  window.__mock = { emit, removeGuild, finishPlaying, finishImport, failImport, reconnect, restartServer, openSettings: openSettingsPage, finishPlacement, openMultitrack, setShortcutConflicts, settings, previewLayouts, mic, queue, items, guilds, ingestions, invites, pairingCodes, devices, requests, soundboard: soundboardMock, CACHED_UPLOAD_SHA, BOARDED_UPLOAD_SHA };
  Object.assign(window.__mock, { saveReplay, pressSaveReplay, recorder });

  window.__TAURI_INTERNALS__ = {
    transformCallback(callback) {
      const id = nextCallback++;
      callbacks.set(id, callback);
      return id;
    },
    invoke(command, args, options) {
      const payload = (args && args.payload) || {};
      switch (command) {
        case 'plugin:event|listen':
          listeners.set(args.event, (listeners.get(args.event) || []).concat(args.handler));
          return Promise.resolve(args.handler);
        case 'media_upload_start': {
          // A cached file starts its ingestion without receiving a part; a
          // forced import always opens a real upload.
          if (!payload.forceRefresh
            && (payload.sha256 === CACHED_UPLOAD_SHA || payload.sha256 === BOARDED_UPLOAD_SHA)) {
            return delay(100, startCachedUpload(payload));
          }
          const uploadId = 'up-' + nextUpload++;
          uploads.set(uploadId, Object.assign({ received: 0, chunks: 0, parts: [] }, payload));
          return delay(100, { uploadId });
        }
        case 'media_upload_chunk': {
          const upload = uploads.get(options && options.headers && options.headers['x-upload-id']);
          if (!upload) {
            return Promise.reject(new Error('upload_not_found'));
          }
          upload.received += (args && args.byteLength) || 0;
          upload.chunks += 1;
          if (args instanceof Uint8Array) {
            upload.parts.push(new Uint8Array(args));
          }
          return delay(400, null);
        }
        case 'media_upload_finish': {
          const upload = uploads.get(payload.uploadId);
          uploads.delete(payload.uploadId);
          return upload ? delay(300).then(() => finishUpload(upload)) : Promise.reject(new Error('upload_not_found'));
        }
        case 'media_upload_cancel':
          return Promise.resolve(uploads.delete(payload.uploadId));
        case 'media_artwork_upload': {
          const headers = (options && options.headers) || {};
          const entry = items.find((candidate) => candidate.id === headers['x-item-id']);
          requests.push({ method: 'PUT', path: `/overlay/media-board/items/${headers['x-item-id']}/artwork`, filename: headers['x-filename'], bytes: (args && args.byteLength) || 0 });
          if (!entry) {
            return delay(100, { ok: false, status: 404, body: { error: 'item_not_found' } });
          }
          entry.artwork = { url: svg(1), width: 640, height: 360 };
          boardChanged(headers['x-guild-id'], 'updated', entry.id);
          return delay(200, { ok: true, status: 200, body: { itemId: entry.id } });
        }
        case 'media_artwork_link': {
          // The shell downloads the link; the mock answers with a picture.
          const picture = '<svg xmlns="http://www.w3.org/2000/svg" width="640" height="360"><rect width="640" height="360" fill="#7c5cff"/></svg>';
          return delay(300, { contentType: 'image/svg+xml', dataBase64: btoa(picture) });
        }
        case 'board_take_guild_removals':
          return Promise.resolve(removals.splice(0));
        case 'board_take_pending_view': {
          const view = pendingView;
          pendingView = null;
          return Promise.resolve(view);
        }
        case 'settings_get':
          return delay(60).then(() => settingsCopy());
        case 'settings_set':
          return delay(60).then(() => applySettingsPatch(payload));
        case 'settings_identify_displays':
          return delay(200).then(() => ({ count: settings.displays.length }));
        case 'settings_test_media':
          return delay(120).then(() => (queue.playing ? { ok: false, reason: 'overlay_busy' } : { ok: true }));
        case 'soundboard_outputs_get':
          return delay(60).then(() => ({
            outputs: [
              { id: '{0.0.0.00000000}.{AAAAAAAA-0000-0000-0000-000000000001}', name: 'Haut-parleurs (Realtek Audio)', default: true },
              { id: '{0.0.0.00000000}.{AAAAAAAA-0000-0000-0000-000000000002}', name: 'Casque (USB Audio)', default: false },
            ],
          }));
        case 'mic_setup_status':
          return delay(80).then(() => micCopy());
        case 'mic_setup_run':
          // The UAC prompt, the change with the audio restart, the check of
          // the microphones, as the shell tells them.
          emit('overlay://mic-setup-progress', { phase: 'consent' });
          mic.running = true;
          return delay(900)
            .then(() => {
              emit('overlay://mic-setup-progress', { phase: 'applying' });
              return delay(300);
            })
            .then(() => {
              emit('overlay://mic-devices-changed', null);
              return delay(900);
            })
            .then(() => {
              emit('overlay://mic-setup-progress', { phase: 'checking' });
              return delay(900);
            })
            .then(() => {
              mic.running = false;
              return micRun(payload);
            });
        case 'recorder_status':
          return delay(40).then(() => recorderStatus());
        case 'recorder_save':
          return delay(400).then(() => saveReplay());
        case 'recorder_take_replay':
          return Promise.resolve(recorder.pending ? recorder.pending.info : null);
        case 'recorder_replay_track': {
          const pending = recorder.pending;
          const buffer = pending && pending.info.id === payload.id ? pending.buffers[payload.index] : undefined;
          return buffer ? delay(30).then(() => buffer.slice(0)) : Promise.reject('unknown_replay');
        }
        case 'recorder_discard_replay': {
          const dropped = Boolean(recorder.pending && recorder.pending.info.id === payload.id);
          if (dropped) {
            recorder.pending = null;
          }
          return Promise.resolve(dropped);
        }
        case 'mic_test_sound':
          return delay(60).then(() =>
            micTest(),
          );
        case 'soundboard_meter_start':
          return delay(300).then(meterStart);
        case 'soundboard_meter_stop':
          meterRun.until = 0;
          return delay(40).then(() => null);
        case 'soundboard_levels_get':
          return Promise.resolve(meterLevels());
        case 'settings_preview_layout':
          previewLayouts.push(JSON.parse(JSON.stringify(payload.guildId ? { ...payload.layout, guildId: payload.guildId } : payload.layout)));
          return Promise.resolve(null);
        case 'settings_placement_start':
          return delay(120).then(() => {
            settings.placing = true;
            placementGuildId = (payload && payload.guildId) || null;
            emit('overlay://device-settings', settingsCopy());
            return { ok: true };
          });
        case 'settings_placement_cancel':
          return delay(60).then(() => finishPlacement(null));
        case 'overlay_check_updates':
          return checkForUpdate();
        case 'overlay_install_update':
          return delay(200).then(() => Promise.reject('Mock : l’installeur ne peut pas être lancé dans le navigateur.'));
        case 'guilds_list':
          return Promise.resolve(guildsCopy());
        case 'guild_api':
          requests.push({ method: payload.method, path: payload.path });
          return delay(latency || 80).then(() => api(payload));
        case 'board_import':
          // Like the server: the first media is already on the target board,
          // the others are copied.
          requests.push({ method: 'POST', path: '/overlay/media-board/import', payload });
          return delay(150).then(() => ({
            ok: true,
            status: 200,
            body: {
              results: (payload.itemIds || []).map((id, index) =>
                index === 0 && payload.itemIds.length > 1
                  ? { sourceItemId: id, status: 'already', itemId: `copy-${id}` }
                  : { sourceItemId: id, status: 'added', itemId: `copy-${id}` }),
            },
          }));
        case 'media_board_get_bindings':
          return Promise.resolve({ bindings: { ...mediaBindings } });
        case 'media_board_set_bindings':
          for (const key of Object.keys(mediaBindings)) {
            delete mediaBindings[key];
          }
          Object.assign(mediaBindings, payload.bindings || {});
          setTimeout(() => emit('overlay://shortcut-conflicts', shortcutConflicts()), 50);
          return Promise.resolve({ ok: true, bindings: payload.bindings || {}, failedAccelerators: [] });
        case 'soundboard_play':
          return delay(30).then(() => startSound(payload.itemId));
        case 'soundboard_preview':
          return delay(30).then(() => previewSound(payload.itemId));
        case 'soundboard_stop':
          meterRun.previewUntil = 0;
          soundboardPlayback.playing = [];
          publishPlayback();
          return Promise.resolve(null);
        case 'soundboard_pause_toggle': {
          const pause = soundboardPlayback.playing.some((sound) => !sound.paused);
          soundboardPlayback.playing.forEach((sound) => {
            sound.paused = pause;
          });
          publishPlayback();
          return Promise.resolve(null);
        }
        case 'soundboard_replay':
          return soundboardHistory.length > 0 ? startSound(soundboardHistory[soundboardHistory.length - 1]) : Promise.resolve(null);
        case 'soundboard_next':
          return stepSound(1);
        case 'soundboard_previous':
          return stepSound(-1);
        case 'soundboard_random':
          return randomSound(payload.categoryId || null);
        case 'soundboard_playback_get':
          return Promise.resolve(playbackCopy());
        case 'soundboard_cache_get':
          return Promise.resolve(soundboardCache());
        case 'soundboard_check_accelerator':
          return delay(40).then(() => checkAccelerator(payload));
        case 'shortcut_conflicts_get':
          return delay(30).then(() => shortcutConflicts());
        case 'media_board_trigger':
          return delay(250, trigger(payload.itemId));
        case 'media_board_stop':
          // Like the server: only the named media is stopped, so a board one
          // media late stops nothing.
          if (queue.playing && (!payload || !payload.jobId || payload.jobId === queue.playing.id)) {
            finishPlaying();
          }
          return Promise.resolve({ ok: true });
        case 'media_board_stop_local':
          // Like the shell: only this device's overlay is cleared, the guild
          // keeps playing (the queue is untouched). A second stop of the same
          // job finds nothing on screen.
          if (!queue.playing || queue.playing.id === locallyStoppedJobId) {
            return Promise.resolve({ ok: false, reason: 'nothing_playing' });
          }
          locallyStoppedJobId = queue.playing.id;
          return Promise.resolve({ ok: true });
        case 'media_board_pause':
          return Promise.resolve(setGuildPause(payload.guildId || guilds.activeGuildId, Boolean(payload.paused)));
        case 'media_board_seek':
          return Promise.resolve(seekPlaying(payload.guildId || guilds.activeGuildId, payload));
        case 'guild_select':
          guilds.activeGuildId = payload.guildId;
          guilds.guilds.forEach((guild) => {
            guild.membership.active = guild.membership.guildId === payload.guildId;
          });
          // Like the shell's `publish_guilds`: the device settings event fires
          // first, then the guild list, before the command answers. The order
          // matters — the settings page used to repaint before the switch.
          emit('overlay://device-settings', settingsCopy());
          emit('overlay://guilds', guildsCopy());
          return Promise.resolve({ ok: true, guilds: guildsCopy() });
        case 'guild_set_muted':
          guilds.guilds.forEach((guild) => {
            if (guild.membership.guildId === payload.guildId) {
              guild.membership.muted = Boolean(payload.muted);
            }
          });
          if (settings.guilds[payload.guildId]) {
            settings.guilds[payload.guildId].muted = Boolean(payload.muted);
          }
          applyMuted(payload.guildId, Boolean(payload.muted));
          return Promise.resolve({ ok: true, guilds: guildsCopy() });
        case 'guild_leave':
          return Promise.resolve({ ok: true, guilds: guildsCopy() });
        case 'pairing_consume': {
          const code = String(payload.code || '').toUpperCase();
          if (code === 'NOPSEUDO' && !String(payload.displayName || '').trim()) {
            return Promise.resolve({ ok: false, message: 'appairage refusé (HTTP 400 - {"error":"display_name_required"})' });
          }
          return Promise.resolve({ ok: false, message: 'appairage refusé (HTTP 404 - {"error":"pairing_code_invalid_or_expired"})' });
        }
        default:
          return Promise.resolve(null);
      }
    },
  };
})();
