# `lc-media` — pipeline média (Phase 5a)

Crate Rust indépendante de la base de données : résolution de sources, téléchargement,
sonde `ffprobe`, transcodage `ffmpeg`, stockage content-addressed et politique de cache.
Elle produit un [`NormalizedMedia`] (chemin sur disque + métadonnées) que la couche de
persistance (`lc-db`, Phase 5b) enregistre ensuite comme `MediaAsset`.

- Pas d'accès SQL, pas d'état global : toutes les fonctions reçoivent leur configuration
  (`MediaConfig`) ; tout accès réseau passe par la garde SSRF/LFI (`guard`) décrite plus bas.
- Aucun `unwrap`/`expect`/`panic`/`dbg` hors tests (lints workspace, `-D warnings`).
- Les binaires externes (`ffmpeg`, `ffprobe`, `yt-dlp`) sont configurables et jamais
  invoqués dans les tests par défaut.

## Vue d'ensemble du pipeline

```
URL brute
   │  source::resolve_source            (normalisation URL, hash SHA-256, offset YouTube)
   │  source::validate_ingest_source    (allowlist http/https + refus IP internes)
   ▼
MediaSource
   │  resolve::resolve_media            (oEmbed / yt-dlp --dump-json / syndication X / HTML TikTok)
   ▼
ResolvedMedia  (titre, auteur, dimensions, kind, carte tweet, URL média directe)
   │  download::download_source         (HTTP streaming borné + garde SSRF, Open Graph, ou yt-dlp)
   ▼
DownloadResult (fichier temporaire + kind/mime devinés)
   │  transcode::normalize_downloaded_media (probe ffprobe → copie ou transcodage ffmpeg)
   ▼
NormalizedMedia (chemin final sous MEDIA_STORAGE_DIR, mime, durée, dimensions, verticalité)
```

`ingest::MediaPipeline` enchaîne ces étapes avec une concurrence bornée par un
`sémaphore` (`MEDIA_MAX_CONCURRENT_INGESTIONS`, défaut 2) et un répertoire temporaire
propre à chaque ingestion. `MEDIA_INGEST_TIMEOUT_MS` ne borne que la phase réseau
(résolution, validation de la cible, attente du permis, téléchargement) ; la
normalisation est bornée par le budget proportionnel de chaque processus ffmpeg
(`transcode::transcode_budget`), et une ingestion locale — sans phase réseau —
n'est jamais coupée par cette échéance.

## API publique

### Erreurs (`error`)

- `MediaErrorCode` : les 11 codes legacy
  `UNSUPPORTED_SOURCE`, `PRIVATE_OR_AUTH_REQUIRED`, `DRM_PROTECTED`, `MEDIA_NOT_FOUND`,
  `BOARD_STORAGE_LIMIT_REACHED`, `CACHE_STORAGE_LIMIT_REACHED`, `FILE_TOO_LARGE`,
  `INVALID_MEDIA`, `TRANSCODE_FAILED`, `DOWNLOAD_TIMEOUT`, `DOWNLOAD_FAILED`, plus le
  code Rust `VIDEO_TOO_LONG` (`VideoDurationLimit`), qui refuse une vidéo dépassant
  `MEDIA_VIDEO_MAX_DURATION_SEC` (HTTP 422, absent du legacy).
  Chaque code expose `as_str()`, `priority()` (ordre de pertinence historique),
  `http_status()` et `legacy_http_status()` (422, contrat REST v1).
- `ApiErrorLabel` : libellés JSON (`invalid_payload`, `unauthorized`,
  `media_ingestion_failed`, `ingest_api_disabled`) pour la parité des routes.
- `MediaError` : `code`, `message` (≤ 500 caractères), `raw_message` (≤ 2000) ;
  `from_http_status`, `classify(raw, fallback)`, `from_command_failure(..)`,
  `most_relevant(other)`.
- Helpers `code_from_http_status` et `classify_code` : mapping HTTP 401/403/404/408/410/
  413/504 puis signaux textuels (DRM, auth, introuvable, timeout, taille, quotas,
  média invalide, source non supportée, transcodage, téléchargement).

### Configuration (`config`)

`MediaConfig { storage, download, video, tools, resolve, translate }`, construite par
`MediaConfig::from_env()` (variables d'environnement), `load()` (alias) ou
`from_pairs(iter)` (tests, sans lire l'environnement global).

| Champ | Variables | Défaut |
|---|---|---|
| `storage.directory` | `MEDIA_STORAGE_DIR` | `./data/media` |
| `storage.cache_ttl` | `MEDIA_CACHE_TTL_HOURS` | 12 h |
| `storage.cache_max_total_bytes` | `MEDIA_CACHE_MAX_TOTAL_MB` | 5120 Mo |
| `storage.board_max_total_bytes` | `MEDIA_BOARD_MAX_TOTAL_MB` | 15360 Mo |
| `download.timeout` | `MEDIA_DOWNLOAD_TIMEOUT_MS` | 180 s |
| `download.ingest_timeout` | `MEDIA_INGEST_TIMEOUT_MS` | 240 s (phase réseau : résolution + téléchargement) |
| `download.max_size_bytes` | `MEDIA_MAX_SIZE_MB` | 2048 Mo |
| `download.max_concurrent_ingestions` | `MEDIA_MAX_CONCURRENT_INGESTIONS` | 2 |
| `download.progressive_max_pipelines` | `MEDIA_PROGRESSIVE_MAX_PIPELINES` | 6 (minimum 1) |
| `download.progressive_max_nvenc` | `MEDIA_PROGRESSIVE_MAX_NVENC` | 3 (`0` = aucun encodage NVENC) |
| `download.parallel_connections` | `MEDIA_HTTP_PARALLEL_CONNECTIONS` | 1 (connexions `Range` parallèles pour une URL directe qui annonce `Accept-Ranges: bytes` ; `1` = flux séquentiel) |
| `download.user_agent` | `MEDIA_USER_AGENT` | Chrome/133 |
| `download.short_url_timeout` | — | 8 s |
| `video.max_height` | `MEDIA_VIDEO_MAX_HEIGHT` | 1080 (H.264 copié : limite sur le petit côté, donc 1080×1920 passe ; vidéo réencodée : hauteur maximale) |
| `video.encoder` | `MEDIA_VIDEO_ENCODER` (`auto`/`libx264`/`h264_nvenc`) | `auto` |
| `video.cpu_preset` / `video.nvenc_preset` | `MEDIA_VIDEO_PRESET` / `MEDIA_VIDEO_NVENC_PRESET` | `ultrafast` / `p4` |
| `video.audio_normalize` | `MEDIA_AUDIO_NORMALIZE_ENABLED` | `true` |
| `video.loudnorm` | `MEDIA_AUDIO_LOUDNORM_I`/`_LRA`/`_TP` | -18 / 11 / -1.5 |
| `video.max_duration_sec` | `MEDIA_VIDEO_MAX_DURATION_SEC` | illimité (vide = aucun plafond, appliqué après la sonde) |
| `tools.ffmpeg` / `tools.ffprobe` / `tools.ytdlp` | `FFMPEG_BINARY` / `FFPROBE_BINARY` / `YTDLP_BINARY` | `ffmpeg` / `ffprobe` / `yt-dlp` |
| `tools.ytdlp_format` | `YTDLP_FORMAT` | sélecteur avc1/mp4 ≤ 1080 |
| `tools.ytdlp_concurrent_fragments` | `YTDLP_CONCURRENT_FRAGMENTS` | 1 |
| `tools.tiktok_cookie` | `TIKTOK_COOKIE` | vide |
| `tools.youtube_cookie` | `YOUTUBE_COOKIE` | vide |
| `translate.enabled` | `MEDIA_TRANSLATE_ENABLED` | `true` |
| `translate.endpoint` | `MEDIA_TRANSLATE_ENDPOINT` | gtx Google |
| `translate.timeout` | `MEDIA_TRANSLATE_TIMEOUT_MS` | 3 s (borné 0,5–10 s) |
| `resolve.twitter_oembed_endpoint` | `TWITTER_OEMBED_ENDPOINT` | conservé mais **plus appelé** (le HTML oEmbed n'était pas lu) |
| `resolve.twitter_video_resolver_base_url` | `TWITTER_VIDEO_RESOLVER_BASE_URL` | `https://vxtwitter.com` |
| `resolve.twitter_card_duration` | `TWITTER_CARD_DURATION_SEC` | 15 s |
| `resolve.youtube_oembed_endpoint` / `tiktok_oembed_endpoint` | — | endpoints publics |
| `resolve.tiktok_comment_endpoint` | `TIKTOK_COMMENT_ENDPOINT` | `https://www.tikwm.com/api/comment` |
| `resolve.language` | `I18N` (préfixe `fr`) | `fr` |

Les valeurs invalides retombent sur le défaut avec un `tracing::warn` ; les minimas sont
forcés (1 h de TTL, 1 Mo, 1 ms, 1 ingestion, 1 pipeline progressif, 1 connexion,
1 fragment). `TIKTOK_COOKIE` et
`YOUTUBE_COOKIE` sont normalisés par `sanitize_tiktok_cookie` /
`sanitize_youtube_cookie` (task-49, AUD-A4-013) puis réécrits par l'importeur
`cookie::import_source_cookie` sous forme d'en-tête `name=value; name=value` : il accepte
un en-tête `Cookie`, le tableau des DevTools Chrome, un fichier Netscape ou le JSON
Cookie-Editor, filtre les domaines du site (YouTube : `youtube.com`, `google.com`,
`googleusercontent.com`, `googlevideo.com` ; TikTok : `tiktok.com`, `tiktokv.com`),
refuse les noms hors jeton RFC 6265 et les valeurs vides, contenant un caractère de
contrôle ou un `;`, plafonne une valeur à 4096 caractères et l'en-tête à 16384, et ne
produit jamais de caractère de contrôle ; la valeur brute n'est **jamais** journalisée
(remplacement par défaut + `warn` sans le contenu). Chaque cookie reste lié à son site : le cookie
TikTok est envoyé à chaque URL TikTok, le cookie YouTube n'est envoyé qu'après un
échec d'authentification (jamais pour une vidéo publique), et aucun cookie n'est
envoyé vers un autre hôte.

### Garde SSRF/LFI (`guard`)

Garde centrale (P0-1, audits AUD-A2/A4/A7/V) appliquée à **toute** requête réseau
(résolutions oEmbed, téléchargements, yt-dlp, redirections) et à la pré-validation REST :

- `parse_media_url(raw)` : allowlist stricte `http`/`https` ; refus de `file:`, `gtts:`,
  `ftp:`, `data:`, `javascript:`, des chemins UNC (`\\host\share`, `//host/share`) et des
  URL avec identifiants intégrés (`user:pass@`). Erreur `UNSUPPORTED_SOURCE`.
- `ip_block_reason(ip)` : refuse loopback, non spécifiée, RFC1918, lien-local
  (169.254/16, métadonnées cloud), multicast, broadcast, 0.0.0.0/8, CGNAT
  (100.64/10), documentation, benchmarking (198.18/15), réservé 240/4 ; côté IPv6 : `::1`,
  `::`, multicast, ULA `fc00::/7`, lien-local `fe80::/10`, documentation `2001:db8::/32`
  et adresses IPv4-mapped reclassées.
- `validate_target(raw) -> ValidatedTarget { url, host, port, addrs }` : résout l'hôte
  (`tokio::net::lookup_host`) **avant** connexion, refuse si **au moins une** adresse
  résolue est interne, déduplique les `SocketAddr`. Erreur `UNSUPPORTED_SOURCE` (cible
  refusée) ou `DOWNLOAD_FAILED` (résolution impossible).
- `build_pinned_client(config, target)` : client `reqwest` avec redirections désactivées,
  `no_proxy()` et `resolve(host, ip)` par adresse validée → la connexion se fait sur
  **l'IP validée** (anti-rebinding DNS).
- `resolve_redirect(current, location)` : jointure relative, allowlist de schéma ;
  `http::send_guarded` suit au maximum `MAX_REDIRECTS = 3` sauts et revalide
  schéma + hôte + IP à chaque saut. Les en-têtes ne sont propagés que vers le même hôte,
  sauf allowlist (`accept`, `accept-language`, `range`, `referer`).
- `http::get_text` / `get_json` bornent les corps texte (4 Mio) et les corps d'erreur
  (8 Kio) ; `resolve_short_url` (URLs courtes TikTok) passe aussi par la garde.
- `html::sanitize_embed_html` (durci task-49, AUD-A4-015) : liste **fermée** de
  tags (`a,p,span,blockquote,br,strong,em,b,i,code,pre,ul,ol,li`) et d'attributs
  (`href,src,alt,title,class,dir,lang,rel,target,width,height`) ; blocs
  `script/style/iframe/object/embed/form` supprimés avec leur contenu,
  commentaires retirés, `href`/`src` limités à `http(s)`, `rel`/`target` forcés
  sur `<a>`, attributs ré-échappés. Aucune heuristique de retrait seule : tout
  ce qui n'est pas autorisé disparaît. Le pendant « carte tweet » côté serveur
  est `apps/lc-server/src/media/html.rs::sanitize_tweet_embed` (Phase 6b).

### Page web (`web`)

- `parse_page(html) -> WebPage { title, width, height, media: Vec<WebMedia> }` : lecture
  générique des balises Open Graph d'une page HTML, partagée par Tenor et par le
  téléchargement des URL inconnues. `WebMedia { url, mime, kind }`.
- Ordre des candidats : vidéos (`og:video:secure_url`, `og:video`, `og:video:url`,
  `twitter:player:stream`) puis images (`og:image`, `twitter:image`), dédupliquées ;
  une image de page vidéo n'est gardée que si le page expose un GIF animé (sinon c'est
  une vignette), un `og:video` de type `text/html` est écarté.
- `allows_ytdlp_fallback(url)` : liste explicite d'hôtes de médias (`YTDLP_FALLBACK_HOSTS`)
  et de leurs sous-domaines ; une URL hors liste n'est jamais passée à `yt-dlp`.

### Sources (`source`)

- `SourceKind` : `YouTube`, `TikTok`, `Twitter`, `Tenor`, `DirectMedia`, `LocalFile`,
  `Gtts`, `Unknown`.
- `MediaSource { original, canonical_url, source_hash, source_kind, start_offset_sec }`.
- `canonicalize_source_url(raw)` : trim, supprime le fragment ; YouTube normalisé en
  `https://www.youtube.com/watch?v=<id>` (y compris `youtu.be`, `shorts`, `embed`, `live`) ;
  TikTok `https://www.tiktok.com/@_/{video|photo}/<id>` ; un partage de
  commentaire conserve `?share_comment_id=<id>` dans l'URL canonique (donc dans
  `source_hash`, une carte par commentaire) ; Tenor `https://tenor.com/view/<id>` depuis
  `/view/<slug>-gif-<id>`, `/embed/<id>`, la locale et la query (partage) ; `file:` et
  `gtts:` conservés.
- `source_hash(url)` : SHA-256 hex minuscule (clé content-addressed).
- `parse_youtube_start_offset(url)` : `t`/`start` en query ou fragment, formats
  `123`, `123s`, `mm:ss`, `hh:mm:ss`, `1h2m3s`.
- `kind_from_url` / `kind_from_mime` / `extension_from_mime` / `mime_from_extension`.
- `validate_ingest_source(raw) -> MediaResult<MediaSource>` : validation complète d'une
  source d'ingestion — canonicalisation, classification, refus de `file:`/`gtts:`/inconnu
  et `guard::validate_target` sur l'URL canonique. **Aucune connexion** n'est ouverte pour
  une cible interne.
- `resolve_source(config, raw)` : suit les redirections TikTok courtes
  (`vm.tiktok.com`, `vt.tiktok.com`, …) via `http::resolve_short_url`, puis passe par
  `validate_ingest_source`.

### Résolution (`resolve`)

`resolve_media(config, source) -> MediaResult<ResolvedMedia>`.

- YouTube : oEmbed (titre/auteur/dimensions) puis repli `yt-dlp --dump-json`.
- Tenor : lecture de la page `/view/<id>` et de ses balises Open Graph — MP4
  (`og:video:secure_url`, `og:video`, `twitter:player:stream`), GIF
  (`og:image`/`twitter:image`), dimensions (`og:video:*` puis `og:image:*`) et titre
  (`og:title`, suffixe « GIF - … » retiré). Le MP4 est préféré au GIF ; sans lui, le GIF
  est téléchargé et normalisé en vidéo par le transcodage.
- TikTok : oEmbed puis scraping de la page (`__UNIVERSAL_DATA_FOR_REHYDRATION__`,
  `__FRONTITY_CONNECT_STATE__`), détection des murs d'authentification, secours sur
  l'embed `/embed/v2/<id>`, extraction des carrousels photo (max 35 slides, 3 candidats
  par slide, 5 candidats audio) et des URL brutes `~tplv-photomode-image`.
- X/Twitter : **une seule requête** sur le payload
  `cdn.syndication.twimg.com/tweet-result` (l'ancien oEmbed n'est plus appelé,
  son HTML n'étant jamais lu). Le payload donne les variantes vidéo, les photos
  du tweet et l'auteur (`user.name`, repli `@handle`) ; il est conservé dans
  `ResolvedMedia.syndication` pour que le téléchargement rende la carte sans
  refaire la requête. Repli sur les balises `og:video:*` et `video.twimg.com`
  uniquement quand la syndication n'a rien renvoyé. Le payload nourrit aussi
  `tweet_card_content` : auteur, texte (`note_tweet` en priorité, lien média
  `t.co` retiré via `display_text_range`), date, photos du parent (`TweetPhoto`,
  max 4, avec leurs `original_info.focus_rects` convertis en rectangles relatifs
  `QuoteImageFocus`), vidéo du parent (`TweetVideo { aspect }` depuis
  `video_info.aspect_ratio`), et le tweet cité (`quoted_tweet`) — auteur, texte,
  photos (max 4, avec repli sur le poster d'une vidéo citée) et sa propre vidéo
  (`quoted_tweet_video_variants`).

### Téléchargement (`download`)

- `download_source(source, resolved, config, temp_dir)` : dispatch par type de source
  (YouTube, TikTok, Twitter, Tenor, page web) après validation de la cible ; les sources
  `file:`/`gtts:` sont **refusées** (`UNSUPPORTED_SOURCE`) — l'ancien `download_local`
  a été supprimé avec la garde LFI.
- HTTP streaming : `reqwest` rustls via `http::send_guarded` (garde SSRF, redirections
  manuelles max 3, corps borné), timeout global, plafond 2 Gio compté au fil de l'eau,
  sniffing des 32 premiers octets. Une réponse HTML est refusée pour un média résolu
  (`DOWNLOAD_FAILED`), mais la première requête d'une page web est lue via
  `http::read_text` (4 Mio) pour en extraire les balises Open Graph sans seconde requête.
  Quand le serveur annonce `Accept-Ranges: bytes` et une taille d'au moins 4 Mo tout
  en restant sous le plafond `download.max_size_bytes`, le
  fichier est téléchargé en `download.parallel_connections` segments `Range`
  (contigus, ≥ 1 Mo chacun, écrits dans des partiels puis concaténés) : la durée
  perçue tombe du temps du fichier complet à celui du segment le plus lent. Tout
  échec (serveur qui ignore `Range`, taille incohérente, réseau) retombe sur le flux
  séquentiel de la réponse initiale, sans seconde requête ; `FILE_TOO_LARGE` est
  propagé tel quel. Le découpage effectif est journalisé à `INFO`
  (`téléchargement : segments parallèles` avec `segments` et `bytes`), un repli à
  `DEBUG`.
- `download_web` (URL `DirectMedia`/`Unknown`) essaie dans l'ordre : le fichier direct
  s'il répond un média ; les candidats Open Graph de la page (`web::parse_page`) — vidéo
  avant image, GIF animé préféré à une vignette WebP/JPEG — chacun via `download_http`
  (garde SSRF, plafond, sniffing) ; puis `yt-dlp` si l'hôte figure dans
  `web::YTDLP_FALLBACK_HOSTS` (Giphy, Imgur, Dailymotion, Vimeo, Streamable, Reddit,
  Twitch, Instagram, Facebook, Kick, Medal, Tumblr, Bilibili…). Une erreur
  `FILE_TOO_LARGE` interrompt la chaîne ; quand tout échoue, l'échec de `yt-dlp` est
  remonté de préférence au message « page HTML », plus utile pour diagnostiquer le
  repli.
- `web::parse_page` lit toutes les balises (`html::meta_contents`), pas seulement la
  première : titre `og:title`/`twitter:title` (suffixe « GIF - … » retiré), dimensions,
  vidéos `og:video:secure_url`/`og:video`/`og:video:url`/`twitter:player:stream`,
  images `og:image`/`twitter:image`. Un `og:video` de type `text/html` (lecteur Vimeo)
  est ignoré, une image de page vidéo n'est retenue que si c'est un GIF animé (sinon
  vignette), et les URL media doivent être `http(s)`.
- `yt-dlp` : la cible est validée (schéma + hôte + IP) avant tout lancement ; format
  avc1/mp4 borné à 1080p, `--max-filesize`, fusion mp4, `--concurrent-fragments`
  (piloté par `YTDLP_CONCURRENT_FRAGMENTS`, jamais passé quand la valeur vaut 1),
  cookies TikTok générés au format
  Netscape ; sur YouTube, un échec auth/bot rejoue avec `youtube:player_client=android` et
  un échec de format rejoue avec un sélecteur relâché.
- `download_tenor` : télécharge `ResolvedMedia.media_url` (MP4) puis, en cas d'échec ou
  d'absence, relit la page et essaie la vidéo et le GIF non encore tentés ; l'erreur
  primaire (taille, accès) est conservée quand tous les candidats échouent.
- `download_tiktok` : si l'URL canonique porte `share_comment_id`, tente
  d'abord la carte de commentaire (`tiktok_comment`) puis, en cas d'échec
  (API indisponible, commentaire introuvable), retombe sur la vidéo ; sinon
  vidéo d'abord, puis carrousel photo (assemblage ffmpeg en 9:16), remontée
  prioritaire des erreurs `FILE_TOO_LARGE` / `PRIVATE_OR_AUTH_REQUIRED`.
- `yt-dlp` imprime aussi le titre de la source (`--print after_move:%(title)s` avant
  `after_move:filepath`) : `parse_ytdlp_output` renvoie `YtdlpOutput { path, title }`
  (`NA`/vide → `None`), le titre atterrit dans `DownloadResult.title`.
- `download_twitter` : le payload de syndication transporté par
  `ResolvedMedia.syndication` pilote le rendu ; il n'est relu que si le résolveur
  ne l'a pas fourni (source reconstruite hors pipeline). Vidéo du parent →
  téléchargée puis incrustée dans une carte vidéo MP4 (fond PNG de la carte + zone
  arrondie où la vidéo est recadrée en couverture, audio du tweet conservé, durée =
  celle de la vidéo) ; photos du parent (1 à 4) → carte tweet PNG façon X (une photo
  pleine largeur, deux côte à côte, trois ou quatre en grille) ; sinon carte texte.
  Une réponse (`in_reply_to_status_id_str`) affiche en plus le tweet parent, déjà
  présent dans `parent` du payload, au-dessus de l'en-tête : auteur, date, texte et
  médias, sans requête supplémentaire ; le `quoted_tweet` du parent n'est pas
  imbriqué. La carte est rendue par `tweet_card` (parley + swash + tiny-skia) :
  en-tête avatar/nom/@handle, bloc parent éventuel, texte, média, date, et bloc de
  citation encadré — nom/@handle, texte et média du tweet cité. Les photos sont
  téléchargées puis converties en PNG par ffmpeg (tiny-skia ne décode que le PNG) ;
  elles sont affichées **en entier** dans une cellule dont la hauteur suit le rapport
  d'aspect (portrait borné à 4:5, paysage à 16:9), avec des marges centrées plutôt
  qu'un recadrage : le `focus_rects` de X n'est plus appliqué. `CARD_MEDIA_MAX_HEIGHT`
  (3200 px) laisse la place aux vidéos verticales 9:16 sans recadrage. L'avatar, les
  photos et les vidéos sont facultatifs : toute erreur les omet sans faire échouer le
  téléchargement (une carte sans vidéo parente retombe sur le PNG si la composition
  échoue). Replis : vidéo brute puis première photo du payload si le rendu de la
  carte échoue, puis `yt-dlp`. Le carrousel Twitter a disparu : les photos passent
  toujours par la carte.
  La traduction est appliquée avant le rendu quand `MEDIA_TRANSLATE_ENABLED` est
  actif et que la langue du tweet diffère de `I18N` (voir `translate.rs`) : le texte
  racine, cité et parent est traduit, et un libellé « Traduit de l'anglais » est
  rendu sous chaque texte concerné. La durée d'affichage d'une carte image est
  calculée au rendu (`card_text_chars`, texte racine + cité + parent) et persistée
  dans `MediaAsset.duration_sec` ; `card_duration_sec` la plafonne à 30 s et ne
  retombe sur `source_title` que pour les anciennes cartes (voir
  `docs/rust/server-ingest.md`, §7).
- `DownloadResult { path, kind, mime, size_bytes, source_url, title, text_chars }`.

### Flux progressif normalisé

Tout lien dont l'acquisition est planifiable passe par le pipeline progressif.
`acquire.rs` planifie et pompe la source dans des fichiers `GrowingFile` (HTTP,
une ou deux pistes `yt-dlp`) ; le serveur enchaîne avec `NormalizingSource`
(`apps/lc-server/src/media/normalizing.rs`), qui mesure le niveau en direct et
fait écrire par ffmpeg une sortie fragmentée lisible avant la fin
(`fragmented.rs`). L'overlay lit cette sortie dès le premier fragment ; à la fin,
`finalize.rs` range le fichier définitif sans seconde normalisation : remux
`faststart` pour un niveau exact, réencodage audio seul au niveau mesuré pour un
niveau estimé. `ProgressiveHead` (`progressive_head.rs`) porte les métadonnées
lues à l'ouverture (content-type, taille annoncée, durée, dimensions).

Un tweet vidéo et un commentaire TikTok partagé (`share_comment_id`) sont lus
dans leur carte (`card_overlay.rs`) : `plan_acquisition` prépare la carte (texte,
auteur, images) et le flux la pose sur la vidéo dans le même processus ffmpeg.
La vidéo reste l'entrée principale du filtre, agrandie à la taille de la carte,
et la carte, percée à l'emplacement de la vidéo, est posée par-dessus : les
horodatages, les reprises et les fenêtres restent ceux de la vidéo. Un tweet
sans vidéo (carte fixe) ou dont la citation porte une seconde vidéo passe par le
téléchargement complet.

Chaque processus `yt-dlp` travaille dans son propre dossier
`acquire-*-work` (fragments, cookies), supprimé à la fin de sa supervision et au
démarrage suivant. `declared_duration.rs` dit si l'en-tête d'un fichier encore
incomplet donne la durée du média entier : seule cette durée, ou celle de la
plateforme, est publiée. Une sortie n'est complète que si sa source l'est et si
ffmpeg a réussi : une source coupée après ses derniers octets donne une sortie
en échec. La pochette intégrée d'un son est extraite à la finalisation
(`embedded_cover`).

Mesures de référence (2026-11-30, serveur local + Brave, URLs
`test-videos.co.uk` sans cache, première image = `loadeddata`) : un ajout board
déclenché pendant l'ingestion affiche sa première image en **354 ms** (5 Mo) et
**775 ms** (30 Mo), contre **1,90 s** et **10,02 s** par le chemin classique ; la
trame `play` part en 285–299 ms. Le gain correspond au téléchargement et au
loudnorm masqués, et suppose que le débit de la source tienne le bitrate de
lecture.

### Cartes tweet (`tweet_card`, `tweet_card_video`)

`tweet_card::render_tweet_card(&TweetCardContent)` rend la carte PNG (1080 px de
large, hauteur 360 à 3200 px) : en-tête avatar/nom/@handle, texte, photos du tweet
ou zone vidéo, date, et bloc de citation. `render_tweet_card_with_slots` renvoie en
plus les zones vidéo (`CardVideoSlot { x, y, width, height, radius, target }`,
`CardVideoTarget::{Parent, Quoted}`) et `build_video_mask_png(width, height, radius)`
produit le masque arrondi correspondant.

`tweet_card_video::compose_tweet_card_video(config, temp_dir, &RenderedCard,
parent_video, quoted_video)` incruste les vidéos dans un MP4 : fond PNG de la carte,
`scale`/`crop` en couverture puis `alphamerge` du masque et `overlay` aux positions
des slots, H.264 `yuv420p` + `faststart`, audio du tweet conservé, durée fixée par la
zone primaire (la vidéo parente). Le masque reste une image unique : `alphamerge` la
répète puis s'arrête avec la vidéo — un masque bouclé produisait un flux infini qui
ne terminait jamais.

### Cartes commentaire TikTok (`tiktok_comment`)

Un partage mobile de commentaire TikTok (`vm.tiktok.com/…` redirigé vers
`/@auteur/video/<id>?share_comment_id=<commentaire>`) est rendu comme une carte
1080 px, au même format sombre que la carte tweet : accent cyan/rose et libellé
« COMMENTAIRE TIKTOK », avatar, nom, `@handle`, date relative française, texte
du commentaire (46 px, hauteur bornée), grille d'images 1 à 4, cœur et compteur
de « j'aime », bulle et nombre de réponses, pied « Commentaire partagé depuis
TikTok ». La hauteur varie de 420 à 2800 px selon le texte et les images.

La carte inclut le média TikTok sous l'en-tête auteur : la vidéo est sondée
(`probe`), sa zone est calculée (portrait 720×1280 max, paysage 984×554 max,
coins arrondis 20 px, centrée) puis incrustée par `compose_tweet_card_video`
dans un MP4 1080 px avec l'audio d'origine. Les publications photo et carrousel
sont d'abord assemblées en diaporama MP4 par `build_carousel_video` (3 s par
image, musique d'origine quand elle existe), ce qui traite aussi une photo
simple comme une vidéo. La hauteur de carte monte alors jusqu'à 3200 px. Si le
média ou la sonde échoue, la carte reste une **image** PNG statique et
l'ingestion continue.

`tiktok_comment::download_tiktok_comment(source, comment_id, config, temp_dir)`
interroge `resolve.tiktok_comment_endpoint` (tikwm, source tierce non
officielle) : pages de 50 commentaires triés par popularité, jusqu'à 4 pages,
avec un intervalle de 1,2 s et un nouvel essai quand l'API répond « Free Api
Limit ». Le commentaire partagé est retrouvé par son identifiant ; les avatars
et images (URL CDN signées) sont téléchargés puis convertis en PNG par ffmpeg
(`download_card_image_png`, plafond 1800 px), comme pour les photos de tweet.
Une API indisponible ou un commentaire absent des pages consultées fait échouer
la carte sans casser l'ingestion : `download_tiktok` reprend la vidéo normale.
Le titre du média contient le texte du commentaire, ce qui permet au serveur de
calculer sa durée d'affichage quand la carte retombe en image
(`apps/lc-server/src/media/display_duration.rs`) ; une carte vidéo garde la
durée du média TikTok.

Les primitives de rendu communes (moteur parley, corps de texte, rectangles
arrondis, avatar, image en couverture) sont dans `card_canvas`, partagé avec
`tweet_card`.

### Sonde (`probe`)

`probe(ffprobe, path, timeout)` → `ProbeInfo { duration_sec, width, height, format_name,
video_codec, audio_codec, pixel_format, has_video, has_audio }`, plus
`probe_args`, `parse_probe_json`, `duration_ceil_sec()`, `is_vertical()`.

Depuis task-49 (AUD-A4-012), `probe_args` insère `-i` **avant** le chemin :
un nom de fichier local commençant par `-` (ex. `-version`) n'est plus
interprété comme une option ffprobe. Test dédié
(`probe_args_protect_option_like_paths`).

### Transcodage (`transcode`)

`normalize_downloaded_media(input, content_type, output_base, config)` :

- détection du type (mime + sonde) ; **images** : `image/svg+xml` est refusé avant
  toute copie (Content-Type, extension `.svg`, ou signature `<?xml`/`<svg` sur
  les 1024 premiers octets) → `INVALID_MEDIA` « image SVG non supportée… » —
  jamais de SVG stocké ni servi tel quel (AUD-A4-004) ; pour les autres images,
  le MIME est dérivé du probe codec d'abord (whitelist png/jpeg/webp/gif/bmp/
  avif), puis du Content-Type distant whitelisté, puis de l'extension, et la
  copie garde une extension normalisée (AUD-A4-010) ;
  audio = copie mp3 ou réencodage `libmp3lame -b:a 192k` (+ loudnorm) ;
  vidéo = copie si H.264/AAC/yuv420p déjà conforme, sinon transcodage
  `-c:v libx264|h264_nvenc -pix_fmt yuv420p -movflags +faststart -c:a aac -b:a 192k`
  avec `scale=-2:1080` et `loudnorm=I=-18:LRA=11:TP=-1.5` optionnels.
- NVENC choisi automatiquement si `ffmpeg -encoders` l'expose ; échec NVENC → nouvel
  essai `libx264`.
- Chaque ffmpeg de normalisation (`measure_audio_level`, remux `CopyVideo`,
  `transcode_video`, encodage MP3) tourne sous `transcode_budget(config, durée)` :
  120 s + 2 s × durée du média, plancher `download.timeout`, plafond 4 h
  (`TRANSCODE_TIMEOUT_CAP_SEC`) ; une durée inconnue retombe sur le plancher. Les
  probes et la copie de fichier gardent leurs délais actuels.
- `finalize` vérifie la taille (> 1024 o), la durée (vidéo > 0), la présence d'une piste
  vidéo et calcule `is_vertical` (hauteur > largeur).
- `build_carousel_video_args` / `build_carousel_video` assemblent un carrousel TikTok
  (`-loop 1 -t 3` par image, `fps=30`, `pad` 9:16, `concat`, audio aac `-shortest`).

### Processus externes (`process`)

`run_command(program, args, timeout)` (ffmpeg/ffprobe/yt-dlp) lance le processus
avec `kill_on_drop` et un timeout ; depuis task-49 (AUD-A4-005) stdout/stderr
sont drainés avec un plafond `MAX_COMMAND_OUTPUT_BYTES = 8 Mio` — au-delà,
l'enfant est tué et l'erreur remonte en `INVALID_MEDIA` (« sortie de … trop
volumineuse »), au lieu d'un buffer mémoire illimité. La limite est
paramétrable en interne (`run_command_with_limit`, privé) pour les tests.

### Stockage et cache (`storage`, `cache`)

- `MediaStorage` : chemins content-addressed `<root>/<source_hash>` + variantes
  `<root>/<source_hash>.<ext>`, `sanitize_hash`, `remove_variants`,
  `remove_other_variants(hash, keep)` (supprime les variantes du même hash sauf le
  fichier publié), `list_variants`, `is_staged_file_name`.
- **Publication atomique (P1-09, task-42)** : toutes les écritures passent par un
  fichier de transit `<stem>.tmp-<8 hex>.<ext>` (`staged_path`) puis
  `MediaStorage::commit_file(staged, final)` = `create_dir_all` du parent,
  `sync_all` best-effort du transit, `rename` atomique, `sync_all` best-effort du
  parent et suppression du transit en cas d'échec. Une annulation, un crash ou un
  `ffmpeg` en échec ne laisse donc jamais un média partiellement publié : l'ancien
  fichier reste intact jusqu'au `rename`, et un reliquat `.tmp-*` est reconnaissable
  et purgé par le serveur (`media::purge`).
- **Racine canonicalisée** : `ensure_canonical()` / `canonical_root()` créent puis
  canonicalisent la racine de stockage et échouent en `DOWNLOAD_FAILED` avec un
  message explicite si ce n'est pas possible (fail-closed : le pipeline ne publie
  jamais dans un chemin non vérifiable).
- **Confinement des suppressions (V2-S, task-46)** : `remove_path` résout d'abord
  la référence (`resolve_reference` : un `storage_path` relatif importé du legacy est
  lu **sous la racine média**, jamais relatif au cwd), refuse les liens symboliques
  (`symlink_metadata`, no-follow) et tout chemin dont la cible canonique sort de la
  racine (`starts_with` sur racine canonicalisée) : `Ok(false)` + `warn`, jamais de
  suppression hors confinement (AUD-V2-S-001/002). `list_variants` ignore les liens
  symboliques et les non-fichiers, et `remove_variants`/`remove_other_variants`
  passent par ce même garde.
- `transcode::normalize_*` produisent dans un transit puis publient via
  `commit_file`, et `ingest` n'appelle `remove_other_variants` qu'**après** succès
  de la publication.
- `cache` : fonctions **pures** (sans I/O ni DB) pour que les quotas soient testables.
  `CacheEntry { key, size_bytes, last_accessed_ms, created_at_ms, pinned, active, stale }`,
  `plan_cache_eviction(entries, required, max, exclude)` (LRU, épinglés hors budget,
  actifs jamais évincés), `plan_board_eviction` (épinglés inactifs seulement),
  `purge_candidates` (TTL 12 h + FAILED/PROCESSING après 2 h), `cache_total_bytes`,
  `board_total_bytes`.

### Ingestion (`ingest`)

- `MediaPipeline::new(config)` puis `ingest_url(raw)` ou `ingest_source(&MediaSource)` →
  `IngestedMedia { source, resolved, download, normalized }`.
- `IngestLimiter` (sémaphore) borne les ingestions simultanées.
- **Single-flight par `source_hash` (P1-09)** : `lock_source_hash(&source.source_hash)`
  sérialise les ingestions concurrentes de la même source (deux requêtes simultanées
  réutilisent/complètent le même fichier au lieu de se supprimer mutuellement) ; les
  verrous sans référence sont élagués. Le verrou est pris au début de la conversion et
  voyage avec la `StagedMedia` : il reste tenu après `publish`, jusqu'à ce qu'elle soit
  abandonnée (`drop`), pour que le serveur écrive la ligne avant qu'une autre ingestion,
  une purge ou une éviction voie le média. Un appelant dont la ligne porte une autre
  empreinte prend aussi ce second verrou avec `StagedMedia::lock_row` : deux verrous se
  prennent toujours dans l'ordre de leurs empreintes (celui du média est relâché puis
  repris s'il doit passer second), donc jamais d'interblocage. La fonction est publique : le worker de purge
  du serveur prend le même verrou avant d'évincer un asset `READY` expiré, pour ne pas
  supprimer des fichiers pendant une ingestion concurrente du même média
  (AUD-V2-S-004). `try_lock_source_hash` (sans attente) sert à l'éviction du budget
  cache : un média dont le verrou est tenu n'est jamais évincé.
- En cas d'échec, l'erreur `MediaError` remonte avec le code legacy ; Phase 5b la
  persiste en `[CODE] message` sur l'asset FAILED.
- Une ingestion réussie publie ses durées à `INFO`, une ligne par étape : `ingestion :
  source résolue` (`resolve_ms`), `ingestion : média prêt` (`wait_ms`, `download_ms`,
  `download_bytes`, `normalize_ms`, `total_ms`) et, côté normalisation,
  `normalisation : média analysé` puis `normalisation : média prêt` (`probe_ms`,
  `encode_ms`, `total_ms`). C'est ce qui rend un délai d'ingestion imputable à la
  résolution, au téléchargement ou à l'encodage.

### Édition (`edit`)

- `EditRecipe` (JSON camelCase envoyé par le board : `segments`, `speed`, `volume`,
  `mute`, `fadeInSec`, `fadeOutSec`, `reverse`, `crop`, `rotate`, `flipH`, `flipV`,
  `output`) ; `EditRecipe::plan(&EditSource)` la valide contre le type, la durée et la
  présence d'une piste son, et rend un `EditPlan` (ou une phrase d'erreur). Une image
  est refusée : elle est éditée dans le board.
- `build_edit_args` (pur, testé) construit le `-filter_complex` : `split`/`trim`/`concat`
  pour plusieurs plages, puis image = recadrage → rotation (`transpose`) → miroirs →
  `reverse` → `setpts` → fondus → côtés pairs sous la hauteur maximale ; son =
  `areverse` → `atempo` chaînés (0,5 à 2 chacun) → `volume` → `afade`. `reverse`
  garde toutes les images en mémoire : une vidéo inversée de plus de 5 s
  (`REVERSE_PIECE_SEC`) est découpée en morceaux égaux, chacun recadré et inversé
  par son propre ffmpeg (MKV H.264 CRF 14 + PCM), recollés du dernier au premier
  par le démultiplexeur concat ; vitesse, volume, fondus et format s'appliquent
  ensuite à l'ensemble. Sorties : MP4
  H.264 yuv420p + AAC `+faststart`, MP3 192 kb/s, ou GIF avec palette (12 i/s, 480 px).
- `apply_edit` l'exécute (repli libx264 si NVENC échoue). Chaque ffmpeg de
  l'édition tourne sous `transcode_budget(config, plan.work_sec())`, comme une
  normalisation : `work_sec` vaut la source lue (décodée depuis son début
  jusqu'à la dernière seconde gardée, la coupe est un `trim`) ou la sortie
  quand un ralenti la rend plus longue. Le timeout de téléchargement (180 s par
  défaut) arrêtait l'édition d'une vidéo d'une heure en cours de route.
  Chaque morceau d'une vidéo inversée (5 s gardées au plus) tourne sous
  `reverse_piece_budget` : le budget de la portion de source qu'il lit, de sa
  première seconde gardée à sa dernière, coupes comprises (`-ss` avant `-i`,
  puis `trim`). Un morceau dans une seule plage garde le timeout de
  téléchargement ; un morceau à cheval sur une coupe d'une heure lisait
  65 min de 1080p en 131 s (mesure du 10/12), à 49 s de ce timeout : une
  source deux fois plus longue l'aurait dépassé. Le montage
  (`compose::apply_compose`, et la mesure du volume de son mixage) suit la même
  règle avec `ComposePlan::work_sec` : la somme des plages de source des clips
  (chaque entrée est cherchée par `-ss`), ou la durée du montage si ses trous la
  rendent plus longue. Test : `crates/lc-media/tests/render_budget.rs` (un
  ffmpeg de test plus lent que le timeout de téléchargement, Unix seulement).
- **Taille de sortie** : un rendu d'édition ou de montage tient sous
  `MEDIA_MAX_SIZE_MB` (2 Go par défaut), la limite que `render_edit` et
  `render_compose` vérifient. Sans plafond, une vidéo longue réencodée en
  `ultrafast` la dépassait : une coupe + vitesse d'une vidéo 1080p de 65 min
  (48 min de sortie) pesait déjà 3,3 Go à 7 min d'encodage, et elle était
  refusée au bout de 9 min.
  - Plafond de débit (`transcode::video_size_cap_args`) : `-maxrate` = 90 % de
    la limite, moins les 192 kb/s de l'audio s'il y en a sur toute la durée,
    répartis sur la durée de **sortie** (après coupes et vitesse ; la durée
    du montage) **plus 2 s** (`transcode::CAP_BUFFER_SEC`) ; `-bufsize` =
    2 × `-maxrate`. Le tampon de l'encodeur part presque plein (90 % avec
    libx264) : il s'ajoute au débit de crête sur la durée, ce qui pèse sur une
    sortie courte. Réparti sur la seule durée de sortie, le plafond laissait
    8 s de 1080p peser 3 037 198 octets pour une limite de 3 000 000, refusés.
    libx264 garde son CRF sous ce plafond, NVENC son VBR à qualité constante
    (`-rc vbr -cq 23`, mode où `-maxrate` borne le débit de crête). Plafond
    d'au moins 100 Mb/s : omis, le rendu est inchangé (avec 2 Go, toute
    sortie de moins de 2 min 32 environ). Durée nulle, négative ou non finie :
    pas de plafond. Limite trop basse pour la durée : plancher de 300 kb/s,
    jamais une valeur négative. Une heure de vidéo avec son sous 2 Go :
    4,1 Mb/s. Mesures (10/12, libx264, bruit 1080p, `edit_ffmpeg`) : 8 s sous
    3 Mo à 81,8 % de la limite, 14,4 s sous 4 Mio à 84,4 %, 30 s sous 8 Mo à
    82,5 %. L'édition de 48 min ci-dessus sortait à 1,79 Gio (vidéo à
    5,18 Mb/s, le plafond d'alors), rendue en 12 min ; image du milieu face à
    la même image de la source : SSIM 0,97, PSNR 46 dB.
  - NVENC tient ce plafond moins serré que libx264 : un rendu NVENC d'édition
    ou de montage au-delà de la limite (coupé par `-fs`,
    `transcode::render_past_size_limit`) est réencodé en libx264, comme après
    un échec de NVENC, au lieu d'être refusé. Un rendu libx264 au-delà de la
    limite n'est pas retenté : `FILE_TOO_LARGE`. Le conteneur de
    `deploy/docker-compose.yml` ne réserve aucun GPU : ce cas ne touche pas la
    production aujourd'hui. Test : `tests/nvenc_size_fallback.rs` (ffmpeg de
    test, Unix).
  - Garde-fou (`transcode::size_guard_args`) : `-fs <limite + 1>` sur toute
    sortie (vidéo, MP3, GIF). ffmpeg s'arrête au premier octet au-delà de la
    limite au lieu d'encoder tout le média ; le fichier coupé dépasse la
    limite, `render_edit`/`render_compose` le refusent avec `FILE_TOO_LARGE`
    et le message habituel. Un fichier de la taille exacte de la limite n'est
    jamais coupé.
  - Morceaux d'une vidéo inversée : ils attendent tous sur le disque la passe
    qui les joint (H.264 `crf 14` + PCM). Sans borne, ceux d'une vidéo 1080p
    de 65 min pesaient 4,86 Go (mesure du 10/12), plus de deux fois la limite,
    et davantage pour une vidéo plus longue. Leur image est plafonnée pour
    qu'ensemble ils tiennent dans `edit::reverse_pieces_max_bytes` (2 × la
    limite) : même calcul sur la durée gardée, PCM stéréo compté
    (1 536 kb/s). Un PCM multicanal peut dépasser ce compte : après chaque
    morceau, `apply_edit` additionne leur taille et arrête l'édition en
    `FILE_TOO_LARGE` (message habituel) dès qu'elle dépasse 2 × la limite ;
    les morceaux sont supprimés. Disque au pire pendant une inversion :
    source + 2 × la limite de morceaux + la sortie (coupée à la limite).
    Tests : `edit::tests::the_pieces_of_a_long_reversed_video_are_capped_to_twice_the_limit`,
    `tests/reverse_pieces_disk.rs` (Unix).
  - Pas de copie sans réencodage dans un rendu : l'édition et le montage
    passent toujours par le graphe de filtres. Le fichier rendu est ensuite
    ingéré sans second encodage, donc sa taille reste celle qui a été vérifiée.
  - Tests : `transcode::tests::the_size_cap_*` (bornes), `edit::tests` et
    `compose::tests` (`*_capped_*`, arguments libx264 et NVENC, audio, GIF),
    et en réel (ignorés, ffmpeg requis)
    `edit_ffmpeg::an_edit_is_capped_to_fit_the_size_limit`,
    `edit_ffmpeg::an_edit_past_the_size_limit_stops_at_the_limit`,
    `compose_ffmpeg::a_montage_is_capped_to_fit_the_size_limit`.
- `MediaPipeline::render_edit(input, kind, &recipe)` sonde le fichier, revalide la
  recette sur la durée réelle, rend dans un dossier temporaire (`RenderedEdit`, supprimé
  au drop) sous un permis d'ingestion, et calcule le SHA-256 du résultat.
- `MediaPipeline::ingest_edited_file_with_hash` ingère ce résultat comme un envoi local,
  **sans** `loudnorm` (la source est déjà normalisée : le volume réglé est conservé et un
  audio n'est pas encodé deux fois) ; un GIF exporté reste une image au lieu d'être
  converti en vidéo comme un GIF animé envoyé.
- Tests réels (ffmpeg requis) : `cargo test -p lc-media --test edit_ffmpeg -- --ignored`.

## Parité legacy et écarts assumés

- Codes, priorités, mapping HTTP et libellés JSON reproduits depuis
  `server/src/services/media/mediaErrors.ts` ; un échec d'ingestion doit être exposé en
  HTTP **422** `{ error: "media_ingestion_failed", code, message }` par la couche REST
  (Phase 3).
- `classify_code` conserve l'ordre historique : un texte contenant à la fois
  `not found` et un signal de corruption est classé `MEDIA_NOT_FOUND` (comportement de
  l'ancien serveur, y compris pour `moov atom not found`).
- Les messages d'erreur sont en français ; les codes et libellés restent en anglais.
- Différences assumées : pas de base de données ni de téléchargement différé (le pipeline
  rend un fichier, la persistance arrive en Phase 5b) ; l'i18n des messages n'est pas
  portée ; la recherche de vignettes/couvertures TikTok couvre les structures rencontrées
  dans le legacy mais peut manquer de nouvelles clés.
- Détection de statut HTTP insensible à la casse (corrige un écart legacy où
  `HTTP/1.1 503` n'était pas reconnu quand la casse différait).
- **Durcissement sécurité assumé (P0-1, task-35)** : le legacy acceptait `file:` (lecture de
  fichiers locaux), les URL `http(s)` vers loopback/RFC1918/métadonnées cloud et suivait les
  redirections sans revalidation. La crate refuse désormais ces cibles
  (`UNSUPPORTED_SOURCE`), résout le DNS avant connexion, se connecte à l'IP validée
  (anti-rebinding) et revalide chaque saut de redirection (max 3). Le serveur pré-valide la
  source dans `POST /ingest` **avant** toute création d'asset (`media_ingestion_failed`
  422, même format que le pipeline) ; le board média est protégé indirectement via
  `MediaPipeline`. Ce refus est un changement de comportement voulu, pas une régression
  de parité.
- **Durcissement stockage (P1-09, task-42)** : publication atomique (transit `.tmp-*` +
  `rename`, jamais de fichier partiel visible), racine canonicalisée fail-closed,
  single-flight par `source_hash`, remplacement des variantes uniquement après succès
  de la publication. Le legacy écrivait directement puis supprimait les anciens fichiers
  avant transcodage (perte de média possible en cas d'échec) : écart voulu.
- **Durcissement confinement purge (V2-S, task-46)** : toute suppression de fichier est
  confinée à la racine média canonicalisée — un `storage_path` relatif (legacy) est résolu
  sous la racine et **jamais** relativement au cwd, les liens symboliques sont refusés
  (`symlink_metadata`, no-follow) et une cible canonique hors racine est ignorée (`warn`,
  pas de suppression). `list_variants` ignore les liens et la purge du serveur déduplique
  les références (deux assets vers le même fichier : le fichier n'est supprimé qu'à la
  dernière référence) sous le verrou `lock_source_hash` avant d'évincer un `READY` expiré,
  et la purge admin (`POST /admin/api/guilds/:id/purge`) passe par le même garde. Écart
  legacy assumé : l'ancien serveur supprimait sans vérifier le confinement
  (AUD-V2-S-001/002/004).
- **Dette P2 résolue (task-49, AUD-COR-13 / AUD-V2-S-003)** : `POST
  /overlay/media-board/items` passe désormais par `MediaService::ingest` — cache
  `READY`/`source_hash`, sémaphore, budget cache, échec (`fail`) ;
  l'asset existant est rafraîchi par le pipeline puis épinglé via `assets::pin`.
  Un `forceRefresh` convertit sous un nom à part (`MediaPipeline::stage_url`,
  `StagedMedia`) pendant que l'ancien média reste servi, et ne publie qu'après
  le budget cache ; s'il échoue, l'ancien média reste en place. Un `forceRefresh`
  remplace aussi la cover
  (`spawn_cover_refresh`) : miniature de plateforme ou frame du nouveau média,
  l'ancienne restant en place jusqu'à l'attachement de la nouvelle, puis son
  fichier est supprimé. Les variantes périmées restent nettoyées lors d'une
  publication réussie (`remove_other_variants`) ; le worker de purge serveur
  traite le reste.
- **Durcissement sécurité COR-15 (task-49)** : SVG refusé et jamais servi, MIME
  image dérivé en priorité du probe, `ffprobe` protégé par `-i`, sorties de
  commandes bornées à 8 Mio (kill + `INVALID_MEDIA`), cookie TikTok validé sans
  log, sanitizers HTML allowlist (oEmbed + carte tweet). Voir
  `docs/rust/server-ingest.md` §5 « Sécurités pipeline ».

## Tests

- 335 tests unitaires dans la crate (URL/hash, résolution offline sur fixtures, parsing
  HTML/JSON — dont l'extraction Open Graph générique (`web::parse_page`) et Tenor, le
  repli vidéo → GIF, la liste d'hôtes du repli `yt-dlp`, la priorité d'erreur de
  `download_web` et la détection des types HTML —, arguments
  ffmpeg, décisions de copie, éviction LRU, configuration, erreurs,
  garde SSRF : schémas/UNC, plages IPv4/IPv6, redirections ; stockage : racine
  canonicalisée fail-closed, chemins de transit, publication atomique, purge ciblée des
  variantes, confinement des suppressions — chemins hors racine refusés, liens
  symboliques ignorés, références relatives résolues sous la racine). Task-49 ajoute :
  refus SVG par MIME et par signature + résolution MIME probe-first (`transcode`),
  `probe_args` protégeant un chemin en `-…`, sortie de commande plafonnée
  (`oversized_output_is_rejected`), validation du cookie TikTok (contrôle de
  caractères, taille), et sanitizer HTML allowlist (XSS, blocs actifs, `rel`/`target`).
  Le rendu des cartes tweet couvre le média, le tweet cité et la réponse : photos du
  parent sous le texte, zone vidéo verticale 9:16 (dims paires, carte jusqu'à
  `CARD_MEDIA_MAX_HEIGHT`), vidéo citée placée dans le bloc de citation, masque
  arrondi, extraction du `quoted_tweet` et du `parent` (auteur, texte, photos
  multiples et vidéo), disposition en lignes façon X (1 photo pleine largeur, 2 côte
  à côte, 3-4 en grille), cellules dont la hauteur suit l'aspect sans recadrage,
  libellés de traduction, et absence de casse quand l'auteur, le texte ou les médias
  manquent.
- Cartes commentaire TikTok : 10 tests unitaires (compteurs français, dates
  relatives, URL de page, carte texte, 0 à 4 images, texte long, RTL/emoji,
  commentaire vide, position de la zone vidéo portrait/paysage, carte vidéo
  avec quatre images sous la limite) et 4 tests `#[ignore]` — galerie de rendus
  écrite dans `target/tiktok-comment-gallery/`, lien court réel → carte vidéo,
  commentaire partagé réel, et carrousel photo TikTok avec diaporama et audio.
- `tests/offline.rs` : 8 tests sur fixtures (`tiktok_video.html`, `tiktok_photo.html`,
  `twitter_syndication.json`, `yt_dlp_dump.json`, `youtube_oembed.json`,
  `tiktok_oembed.json`) et sur la classification/canonicalisation Tenor (lien partagé
  `/fr/view/…-gif-<id>`, `/embed/<id>`, recherche et CDN inchangés).
- `tests/ssrf_guard.rs` : 5 tests d'intégration sans réseau — refus loopback **avant toute
  connexion** (sentinelle `TcpListener` + `accept()`/`WouldBlock`), schémas/UNC refusés,
  redirection interne refusée, IP publique littérale acceptée sans DNS, plages
  privées/métadonnées refusées.
- `tests/tweet_card_ffmpeg.rs` : 2 tests `#[ignore]` de composition réelle — vidéo 16:9
  et vidéo verticale 9:16 incrustées dans la carte (durée conservée, largeur de carte
  1080, H.264) ; nécessitent `ffmpeg`.
- `tests/network.rs` : 16 tests marqués `#[ignore]` (YouTube e2e, Tenor e2e — page
  partagée → MP4, `source_kind` et titre —, Giphy et Imgur e2e via Open Graph,
  image directe Brave sans extension de fichier, Dailymotion e2e via le repli `yt-dlp`,
  TikTok en ligne,
  cartes tweet — texte, photo, tweet cité, vidéo —, échantillon `testsrc` ffmpeg) ;
  ils nécessitent réseau + `ffmpeg`/`yt-dlp`.
- Doctest de la crate : 1.

Commandes :

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CARGO_BUILD_JOBS = "4"
cargo fmt -p lc-media -- --check
cargo clippy -p lc-media --all-targets -- -D warnings
cargo test -p lc-media
cargo test -p lc-media --test network -- --ignored   # réseau + binaires requis
```

## Points ouverts / TODO Phase 5b

1. Persistance des assets : insertion `MediaAsset` PROCESSING → READY/FAILED, erreur
   `[CODE] message` (≤ 500), TTL et `last_accessed_at` — fait côté serveur (Phase 5b) ;
   worker de purge des lignes/fichiers orphelins — fait côté serveur
   (`apps/lc-server/src/media/purge.rs`, task-42).
2. Application des plans de cache : lecture des `CacheEntry` depuis la DB, suppression des
   fichiers + lignes, propagation des erreurs `CACHE_STORAGE_LIMIT_REACHED` /
   `BOARD_STORAGE_LIMIT_REACHED` — fait côté serveur (`media/quotas.rs`).
3. Annulation et arrêt propre : le `sémaphore` borne la concurrence ; les
   processus externes sont lancés avec `kill_on_drop`, donc le drop de la future
   d'ingestion (shutdown axum/abandon de handler) tue `ffmpeg`/`yt-dlp`. Un
   `CancellationToken` explicite n'est pas encore propagé (ligne `PROCESSING`
   nettoyée par le worker de purge après 2 h) (exigence audit S10, partiellement
   couverte).
4. `MediaPipeline` : brancher la file d'attente Phase 5b (workers, reprise après crash,
   quotas globaux) et exposer des métriques `tracing` agrégées (les durées par étape
   sont déjà loggées à `INFO`, cf. « Ingestion »).
5. URL signées HMAC (`MEDIA_URL_SECRET`, TTL) : implémentation côté serveur Phase 3,
   hors périmètre `lc-media`.
6. Tests réseau : ajouter un environnement de CI optionnel avec `ffmpeg`/`yt-dlp` et des
   fixtures HTTP servies localement pour tester le streaming sans accès Internet.

## Conversion speed (measured 2026-11-15)

"Conversion…" on the board covers everything the server does after the upload
(or, for a link, the download itself): probe, ffmpeg, storage. Measured with
ffmpeg 9.0 on generated 30 s samples, process pinned to 4 cores:

| Input | Before | After |
|---|---|---|
| H.264 + AAC MP4 ≤ 1080p | file copy, 0.01 s | unchanged |
| H.264 1080p + Opus/AAC in MKV (OBS recording), MP4 + MP3 track | full transcode, 11.7 s | video stream copied, audio only, 0.6 s |
| same, `MEDIA_AUDIO_NORMALIZE_ENABLED=false`, AAC track | full transcode, 11.7 s | remux, 0.4 s |
| HEVC 2160p → 1080p | 7.2 s (decoding 4.0 s, scaling 1.6 s, x264 `ultrafast` 1.6 s) | unchanged: nothing left to save without lowering quality |
| MP3 3 min | 1.6 s, of which `loudnorm` 1.4 s | unchanged |

Rules (`transcode::plan_video`):

- `CopyFile`: MP4/MOV, H.264 yuv420p, AAC or no audio, short side ≤ max
  height — copied as it is (no loudnorm, as before). A vertical 720×1280 or
  1080×1920 picture is therefore copied with the default limit of 1080.
- `CopyVideo`: the picture is H.264 yuv420p, short side ≤ max height, but the container or
  the audio codec is not: `-c:v copy`, audio encoded to AAC through `loudnorm`
  (or copied when it is AAC and normalization is off), `+faststart`. If ffmpeg
  refuses the copy, the full transcode runs.
- `Transcode`: everything else, scaled to at most the max height (a vertical
  HEVC 1080×1920 becomes 608×1080: the height of a 1080p screen).

Also: a `loudnorm` output is set back to 48 kHz (it was left at 96 kHz AAC);
NVENC is tested once per process, in the background at server startup, with a real tiny encode instead of reading
`ffmpeg -encoders` before every transcode (a CPU-only build that lists
`h264_nvenc` no longer starts each transcode with a failed NVENC attempt); a
plain copy is not probed a second time.
