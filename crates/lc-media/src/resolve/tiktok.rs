//! Résolution TikTok : oEmbed puis extraction de la page HTML (carrousels
//! photo/vidéo). La logique reprend l'ancien serveur : données
//! `__UNIVERSAL_DATA_FOR_REHYDRATION__`, repli `__FRONTITY_CONNECT_STATE__`,
//! nouvelle tentative `/video/` pour les pages `/photo/`, page embed, puis
//! repérage des images `~tplv-photomode-image` dans le HTML brut pour les
//! carrousels.

use std::sync::OnceLock;

use regex::Regex;
use reqwest::header::{HeaderMap, SET_COOKIE};
use serde::Deserialize;
use serde_json::Value;

use lc_domain::MediaKind;

use crate::config::{MediaConfig, TIKTOK_PAGE_USER_AGENT};
use crate::download::parse_cookie_pairs;
use crate::error::MediaResult;
use crate::html;
use crate::http;
use crate::source::{
    is_tiktok_music_url, kind_from_url, tiktok_post_kind, MediaSource, SourceKind,
};

use super::{encode_query_component, ResolvedMedia};

/// Endpoint oEmbed TikTok.
pub const TIKTOK_OEMBED_ENDPOINT: &str = "https://www.tiktok.com/oembed";
/// Endpoint des pages embed TikTok.
pub const TIKTOK_EMBED_ENDPOINT: &str = "https://www.tiktok.com/embed/v2";
/// Nombre maximal d'images d'un carrousel legacy.
pub const MAX_CAROUSEL_IMAGES: usize = 35;
/// Nombre maximal de candidats retenus par slide.
pub const MAX_CANDIDATES_PER_SLIDE: usize = 3;
/// Nombre maximal de pistes audio candidates.
pub const MAX_AUDIO_CANDIDATES: usize = 5;
/// Maximum number of video candidates kept after ordering.
const MAX_VIDEO_CANDIDATES: usize = 8;
/// Maximum number of video candidates collected before ordering.
const MAX_COLLECTED_VIDEO_CANDIDATES: usize = 64;
/// Marqueurs textuels d'un contenu privé/authentifié.
pub const AUTH_REQUIRED_MARKERS: &[&str] = &[
    "log in to tiktok",
    "connecte-toi à tiktok",
    "login required",
    "private video",
    "video currently unavailable",
    "this post is private",
    "this video is private",
];

static PHOTO_URL_REGEX: OnceLock<Option<Regex>> = OnceLock::new();

/// Candidat média (URL + type attendu).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaCandidate {
    /// URL directe du média.
    pub url: String,
    /// Type de média attendu.
    pub kind: MediaKind,
    /// Type MIME attendu, si connu.
    pub mime: Option<String>,
    /// Codec reported by the page (`CodecType`), e.g. `"h264"`.
    pub codec: Option<String>,
    /// Width reported by the page (`PlayAddr.Width`), if known.
    pub width: Option<i64>,
    /// Height reported by the page (`PlayAddr.Height`), if known.
    pub height: Option<i64>,
    /// Cookies de la réponse HTTP qui a servi cette URL.
    ///
    /// Une URL `playAddr` porte `tk=tt_chain_token` : le CDN valide ce jeton
    /// contre la réponse qui a signé l'URL. Les cookies d'une autre réponse
    /// (page embed, nouvel essai `/video/`) ne valent donc pas pour elle et
    /// déclenchent un 403.
    pub session_cookies: Vec<(String, String)>,
}

/// Données extraites d'une page TikTok.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TikTokPage {
    /// Identifiant de la publication, si connu.
    pub item_id: Option<String>,
    /// URL canonique de la publication, si connue.
    pub canonical_url: Option<String>,
    /// Description de la publication.
    pub title: Option<String>,
    /// Auteur (uniqueId ou pseudo).
    pub author: Option<String>,
    /// Candidats vidéo directs.
    pub video_candidates: Vec<MediaCandidate>,
    /// Slides photo : chaque slide est une liste de candidats.
    pub photo_slides: Vec<Vec<MediaCandidate>>,
    /// Candidats audio (musique de fond).
    pub audio_candidates: Vec<MediaCandidate>,
    /// Cover picture of the post (its thumbnail), if any.
    pub cover: Option<String>,
    /// La page exige une authentification ou est privée.
    pub auth_required: bool,
}

impl TikTokPage {
    /// `true` si la page ne contient aucun média exploitable.
    pub fn is_empty(&self) -> bool {
        self.video_candidates.is_empty()
            && self.photo_slides.is_empty()
            && self.audio_candidates.is_empty()
    }

    /// `true` si la page ne contient que la piste musicale.
    ///
    /// C'est une page incomplète pour une publication visuelle : TikTok a
    /// servi la musique sans le flux vidéo ni les slides photo.
    pub fn has_only_audio(&self) -> bool {
        self.video_candidates.is_empty()
            && self.photo_slides.is_empty()
            && !self.audio_candidates.is_empty()
    }

    /// `true` si la page doit être rechargée (session `ttwid` ou embed).
    ///
    /// Une page vide est toujours retentée ; une page qui ne sert que la
    /// musique l'est seulement pour une publication vidéo/photo, jamais pour
    /// une page musique dont l'audio est le média attendu.
    pub fn needs_visual_retry(&self, expects_visual: bool) -> bool {
        self.is_empty() || (expects_visual && self.has_only_audio())
    }

    /// `true` si la publication doit devenir une vidéo de carrousel.
    pub fn should_build_carousel(&self) -> bool {
        self.photo_slides.len() > 1
            || (self.photo_slides.len() == 1 && !self.audio_candidates.is_empty())
    }

    /// Orders video candidates by playback preference, then keeps the first
    /// [`MAX_VIDEO_CANDIDATES`].
    ///
    /// H.264 streams within `max_height` on their short side come first because
    /// the server only copies those; the other codecs follow, then candidates whose height is
    /// unknown, then those above the limit. The sort is stable, so candidates
    /// that share a rank keep their current order. Truncating only after the
    /// sort keeps the short variants that a lower `max_height` selects.
    pub fn order_video_candidates(&mut self, max_height: Option<u32>) {
        self.video_candidates
            .sort_by_key(|candidate| video_priority(candidate, max_height));
        self.video_candidates.truncate(MAX_VIDEO_CANDIDATES);
    }
}

/// Sort key of a video candidate for [`TikTokPage::order_video_candidates`].
///
/// Rank 0 is H.264 within the limit, rank 1 another codec within the limit
/// (both tallest first), rank 2 an unknown height (stable order), and rank 3 a
/// candidate above the limit (shortest first). H.264 is limited by its short
/// side, the rule of [`crate::transcode::plan_video`] for a copy. Another codec
/// is encoded again to at most the maximum height, so a taller source only
/// costs time. The height is negated with saturation so a hostile `i64::MIN`
/// cannot overflow.
fn video_priority(candidate: &MediaCandidate, max_height: Option<u32>) -> (u8, i64) {
    let is_h264 = candidate
        .codec
        .as_deref()
        .is_some_and(|codec| codec.eq_ignore_ascii_case("h264"));
    let Some(height) = candidate.height else {
        return (2, 0);
    };
    let limited_side = match candidate.width {
        Some(width) if is_h264 => width.min(height),
        _ => height,
    };
    if max_height.is_none_or(|max| limited_side <= i64::from(max)) {
        (if is_h264 { 0 } else { 1 }, height.saturating_neg())
    } else {
        (3, height)
    }
}

#[derive(Debug, Deserialize)]
struct TikTokOEmbed {
    title: Option<String>,
    author_name: Option<String>,
    thumbnail_url: Option<String>,
}

/// Construit l'URL oEmbed d'une publication TikTok.
pub fn build_oembed_url(url: &str) -> String {
    format!(
        "{TIKTOK_OEMBED_ENDPOINT}?url={}",
        encode_query_component(url)
    )
}

/// Construit l'URL de la page embed d'une publication.
pub fn build_embed_url(item_id: &str) -> String {
    format!("{TIKTOK_EMBED_ENDPOINT}/{item_id}")
}

/// Remplace le segment `photo` d'une URL TikTok par `video`.
///
/// La page `/photo/<id>` ne sert plus les données de la publication ; la
/// variante `/video/<id>` (même compte, même identifiant) les contient
/// encore. La query string et le fragment sont abandonnés. Renvoie `None`
/// quand l'URL n'est pas de la forme `/photo/<chiffres>`.
pub fn photo_to_video_url(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url.trim()).ok()?;
    let mut segments: Vec<String> = parsed.path_segments()?.map(str::to_string).collect();
    let index = segments
        .windows(2)
        .position(|pair| pair[0] == "photo" && is_digits(&pair[1]))?;
    segments[index] = "video".to_string();
    parsed.set_path(&format!("/{}", segments.join("/")));
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// En-têtes HTTP utilisés pour les requêtes TikTok.
pub fn tiktok_headers(config: &MediaConfig) -> Vec<(String, String)> {
    let mut headers = vec![
        ("User-Agent".to_string(), TIKTOK_PAGE_USER_AGENT.to_string()),
        (
            "Accept-Language".to_string(),
            "fr-FR,fr;q=0.9,en;q=0.8".to_string(),
        ),
    ];
    if let Some(cookie) = &config.tools.tiktok_cookie {
        if !cookie.trim().is_empty() {
            headers.push(("Cookie".to_string(), cookie.trim().to_string()));
        }
    }
    headers
}

/// Referer de repli pour le CDN TikTok (sans URL canonique de publication).
pub const TIKTOK_REFERER: &str = "https://www.tiktok.com/";

/// En-têtes pour télécharger un candidat : ceux de la page, plus le Referer
/// (URL de la publication) et les cookies de la réponse qui a fourni l'URL
/// (prioritaires sur `TIKTOK_COOKIE`). Sans eux le CDN répond 403.
pub fn media_headers(
    config: &MediaConfig,
    page: &TikTokPage,
    candidate: &MediaCandidate,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = tiktok_headers(config)
        .into_iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("Cookie"))
        .collect();
    let referer = page
        .canonical_url
        .as_deref()
        .filter(|url| url.starts_with(TIKTOK_REFERER))
        .unwrap_or(TIKTOK_REFERER);
    headers.push(("Referer".to_string(), referer.to_string()));
    let mut cookies = config
        .tools
        .tiktok_cookie
        .as_deref()
        .map(parse_cookie_pairs)
        .unwrap_or_default();
    for (name, value) in &candidate.session_cookies {
        match cookies.iter_mut().find(|(known, _)| known == name) {
            Some(existing) => existing.1.clone_from(value),
            None => cookies.push((name.clone(), value.clone())),
        }
    }
    if !cookies.is_empty() {
        let joined = cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        headers.push(("Cookie".to_string(), joined));
    }
    headers
}

/// Extrait les paires nom/valeur des en-têtes `Set-Cookie` d'une réponse.
pub fn session_cookies_from_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| {
            let pair = value.split(';').next()?;
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Paires d'en-têtes empruntées pour les helpers HTTP.
pub fn header_pairs(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

/// Résout une publication TikTok.
pub async fn resolve_tiktok(
    source: &MediaSource,
    config: &MediaConfig,
) -> MediaResult<ResolvedMedia> {
    let canonical_url = source.canonical_url.clone();
    let oembed = fetch_oembed(&canonical_url, config).await.ok();
    let page_result = fetch_tiktok_page(config, &canonical_url).await;
    match page_result {
        Ok(page) => {
            let canonical_url = page
                .canonical_url
                .clone()
                .unwrap_or_else(|| canonical_url.clone());
            let has_video = !page.video_candidates.is_empty();
            let music = is_tiktok_music_url(&canonical_url);
            let kind = if has_video || page.should_build_carousel() {
                MediaKind::Video
            } else if !page.photo_slides.is_empty() {
                MediaKind::Image
            } else if music {
                MediaKind::Audio
            } else {
                kind_from_url(&canonical_url).unwrap_or(MediaKind::Video)
            };
            // Une page musique n'a pas de flux vidéo : son média principal est
            // la piste audio exposée par la page. Les publications visuelles
            // gardent la vidéo comme seul média principal.
            let selected = page.video_candidates.first().or_else(|| {
                (music && page.photo_slides.is_empty())
                    .then(|| page.audio_candidates.first())
                    .flatten()
            });
            Ok(ResolvedMedia {
                source_kind: SourceKind::TikTok,
                source_hash: source.source_hash.clone(),
                title: page
                    .title
                    .or_else(|| oembed.as_ref().and_then(|oembed| oembed.title.clone())),
                author: page.author.or_else(|| {
                    oembed
                        .as_ref()
                        .and_then(|oembed| oembed.author_name.clone())
                }),
                thumbnail_url: page.cover.clone().or_else(|| {
                    oembed
                        .as_ref()
                        .and_then(|oembed| oembed.thumbnail_url.clone())
                }),
                kind: Some(kind),
                media_url: selected.map(|candidate| candidate.url.clone()),
                mime: selected.and_then(|candidate| candidate.mime.clone()),
                canonical_url,
                ..ResolvedMedia::from_source(source)
            })
        }
        Err(page_error) => match oembed {
            Some(oembed) => {
                let kind = if is_tiktok_music_url(&canonical_url) {
                    MediaKind::Audio
                } else {
                    kind_from_url(&canonical_url).unwrap_or(MediaKind::Video)
                };
                Ok(ResolvedMedia {
                    title: oembed.title,
                    author: oembed.author_name,
                    thumbnail_url: oembed.thumbnail_url,
                    kind: Some(kind),
                    canonical_url,
                    source_hash: source.source_hash.clone(),
                    source_kind: SourceKind::TikTok,
                    ..ResolvedMedia::from_source(source)
                })
            }
            None => Err(page_error),
        },
    }
}

async fn fetch_oembed(canonical_url: &str, config: &MediaConfig) -> MediaResult<TikTokOEmbed> {
    http::get_json(
        &config.download,
        &build_oembed_url(canonical_url),
        config.resolve.oembed_timeout,
    )
    .await
}

/// Récupère et analyse la page TikTok (repli `/video/` puis page embed).
pub async fn fetch_tiktok_page(
    config: &MediaConfig,
    canonical_url: &str,
) -> MediaResult<TikTokPage> {
    let headers = tiktok_headers(config);
    let expects_visual = tiktok_post_kind(canonical_url).is_some();
    let mut parsed = fetch_page_with_session(
        config,
        canonical_url,
        config.download.timeout,
        &headers,
        expects_visual,
    )
    .await?;
    // Une page `/photo/` ne sert plus les données de la publication : on
    // retente la même publication en `/video/` avant le repli embed.
    if parsed.needs_visual_retry(expects_visual) {
        if let Some(video_url) = photo_to_video_url(canonical_url) {
            if let Ok(video_page) = fetch_page_with_session(
                config,
                &video_url,
                config.download.timeout,
                &headers,
                expects_visual,
            )
            .await
            {
                parsed.merge(video_page);
            }
        }
    }
    let needs_embed = parsed.auth_required || parsed.needs_visual_retry(expects_visual);
    if needs_embed {
        if let Some(item_id) = parsed.item_id.clone() {
            if let Ok(embed_page) = fetch_page_with_session(
                config,
                &build_embed_url(&item_id),
                config.resolve.oembed_timeout,
                &headers,
                expects_visual,
            )
            .await
            {
                parsed.merge(embed_page);
            }
        }
    }
    parsed.order_video_candidates(Some(config.video.max_height));
    Ok(parsed)
}

/// Récupère une page et lui associe les cookies de sa réponse.
async fn fetch_page_with_session(
    config: &MediaConfig,
    url: &str,
    timeout: std::time::Duration,
    headers: &[(String, String)],
    expects_visual: bool,
) -> MediaResult<TikTokPage> {
    let mut page = fetch_parsed_page(config, url, timeout, headers, &[]).await?;
    let configured_cookies = config
        .tools
        .tiktok_cookie
        .as_deref()
        .map(parse_cookie_pairs)
        .unwrap_or_default();
    let has_ttwid = page.has_session_cookie("ttwid")
        || configured_cookies
            .iter()
            .any(|(name, value)| name == "ttwid" && !value.is_empty());
    if !page.needs_visual_retry(expects_visual) || has_ttwid {
        return Ok(page);
    }
    // TikTok sert parfois une session anonyme incomplète (aucun `ttwid`) :
    // son `tt_chain_token` n'est pas reconnu par le CDN et toutes les URL
    // signées répondent 403. Un `ttwid` de navigateur force une session
    // complète, stable sur les tentatives suivantes.
    let Some(ttwid) = fetch_ttwid(config).await else {
        return Ok(page);
    };
    let mut session_headers = headers.to_vec();
    append_cookie(&mut session_headers, "ttwid", &ttwid);
    let inherited = [("ttwid".to_string(), ttwid)];
    match fetch_parsed_page(config, url, timeout, &session_headers, &inherited).await {
        Ok(retry) if !retry.is_empty() => {
            // La page initiale peut contenir l'identifiant de l'item sans
            // flux visuel : on fusionne plutôt que de perdre ces métadonnées.
            page.merge(retry);
            Ok(page)
        }
        _ => Ok(page),
    }
}

/// Obtient un `ttwid` depuis la page d'accueil TikTok (quelques tentatives :
/// la réponse peut elle aussi omettre le cookie).
async fn fetch_ttwid(config: &MediaConfig) -> Option<String> {
    let headers = tiktok_headers(config);
    for _ in 0..4 {
        let response = match http::get_text(
            &config.download,
            TIKTOK_REFERER,
            config.download.timeout,
            &header_pairs(&headers),
        )
        .await
        {
            Ok(response) => response,
            Err(_) => continue,
        };
        if let Some((_, value)) = session_cookies_from_headers(&response.headers)
            .into_iter()
            .find(|(name, _)| name == "ttwid")
        {
            return Some(value);
        }
    }
    None
}

/// Ajoute `nom=valeur` à l'en-tête `Cookie` existant, ou le crée.
fn append_cookie(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    match headers
        .iter_mut()
        .find(|(key, _)| key.eq_ignore_ascii_case("Cookie"))
    {
        Some((_, existing)) => {
            if !existing.trim().is_empty() {
                existing.push_str("; ");
            }
            existing.push_str(name);
            existing.push('=');
            existing.push_str(value);
        }
        None => headers.push(("Cookie".to_string(), format!("{name}={value}"))),
    }
}

async fn fetch_parsed_page(
    config: &MediaConfig,
    url: &str,
    timeout: std::time::Duration,
    headers: &[(String, String)],
    inherited_cookies: &[(String, String)],
) -> MediaResult<TikTokPage> {
    let response = http::get_text(&config.download, url, timeout, &header_pairs(headers)).await?;
    let mut cookies = inherited_cookies.to_vec();
    for (name, value) in session_cookies_from_headers(&response.headers) {
        match cookies.iter_mut().find(|(known, _)| *known == name) {
            Some(existing) => existing.1 = value,
            None => cookies.push((name, value)),
        }
    }
    let mut page = parse_page_html(&response.body, &response.final_url);
    page.attach_session_cookies(cookies);
    Ok(page)
}

impl TikTokPage {
    /// `true` si au moins un candidat porte ce cookie de session.
    fn has_session_cookie(&self, name: &str) -> bool {
        self.video_candidates
            .iter()
            .chain(self.audio_candidates.iter())
            .chain(self.photo_slides.iter().flatten())
            .any(|candidate| {
                candidate
                    .session_cookies
                    .iter()
                    .any(|(cookie_name, value)| cookie_name == name && !value.is_empty())
            })
    }

    /// Associe à chaque candidat les cookies de la réponse qui l'a fourni.
    ///
    /// Une réponse TikTok signe ses URL avec son propre `tt_chain_token` :
    /// les cookies doivent donc voyager avec les candidats, pas avec la page.
    fn attach_session_cookies(&mut self, cookies: Vec<(String, String)>) {
        for candidate in &mut self.video_candidates {
            candidate.session_cookies.clone_from(&cookies);
        }
        for candidate in &mut self.audio_candidates {
            candidate.session_cookies.clone_from(&cookies);
        }
        for slide in &mut self.photo_slides {
            for candidate in slide {
                candidate.session_cookies.clone_from(&cookies);
            }
        }
    }

    fn merge(&mut self, other: TikTokPage) {
        if self.canonical_url.is_none() {
            self.canonical_url = other.canonical_url;
        }
        if self.item_id.is_none() {
            self.item_id = other.item_id;
        }
        if self.title.is_none() {
            self.title = other.title;
        }
        if self.author.is_none() {
            self.author = other.author;
        }
        self.auth_required = self.auth_required && other.auth_required;
        // Chaque candidat garde les cookies de sa propre réponse : ceux de
        // `other` ne doivent jamais remplacer ceux déjà collectés.
        push_candidates(&mut self.video_candidates, other.video_candidates);
        push_candidates(&mut self.audio_candidates, other.audio_candidates);
        for slide in other.photo_slides {
            if self.photo_slides.len() < MAX_CAROUSEL_IMAGES && !slide.is_empty() {
                self.photo_slides.push(slide);
            }
        }
        self.photo_slides.retain(|slide| !slide.is_empty());
        self.video_candidates
            .truncate(MAX_COLLECTED_VIDEO_CANDIDATES);
        self.audio_candidates.truncate(MAX_AUDIO_CANDIDATES);
    }
}

fn push_candidates(target: &mut Vec<MediaCandidate>, candidates: Vec<MediaCandidate>) {
    for candidate in candidates {
        if let Some(known) = target.iter_mut().find(|known| known.url == candidate.url) {
            // The URL was already collected without metadata (e.g. through a
            // bare `playAddr`): keep what the incoming candidate knows.
            if known.codec.is_none() {
                known.codec = candidate.codec;
            }
            if known.width.is_none() {
                known.width = candidate.width;
            }
            if known.height.is_none() {
                known.height = candidate.height;
            }
        } else {
            target.push(candidate);
        }
    }
}

/// Analyse le HTML d'une page TikTok.
pub fn parse_page_html(page_html: &str, page_url: &str) -> TikTokPage {
    let mut page = TikTokPage {
        item_id: extract_item_id(page_url),
        ..TikTokPage::default()
    };
    let mut payloads = Vec::new();
    for identifier in [
        "__UNIVERSAL_DATA_FOR_REHYDRATION__",
        "__FRONTITY_CONNECT_STATE__",
    ] {
        if let Some(value) = html::script_json(page_html, identifier) {
            payloads.push(value);
        }
    }
    for payload in &payloads {
        if page.canonical_url.is_none() {
            page.canonical_url = find_string(payload, "canonical");
        }
        if page.title.is_none() {
            page.title = find_string(payload, "desc");
        }
        if page.author.is_none() {
            page.author =
                find_string(payload, "uniqueId").or_else(|| find_string(payload, "nickname"));
        }
        if page.cover.is_none() {
            page.cover = ["originCover", "cover"]
                .into_iter()
                .filter_map(|key| find_string(payload, key))
                .find(|url| url.starts_with("https://"));
        }
        if find_bool(payload, "privateItem")
            || find_bool(payload, "secret")
            || find_bool(payload, "forFriend")
        {
            page.auth_required = true;
        }
        collect_video_candidates(payload, &mut page.video_candidates);
        collect_audio_candidates(payload, &mut page.audio_candidates);
        collect_photo_slides(payload, &mut page.photo_slides, 0);
    }
    if page.canonical_url.is_none() {
        page.canonical_url = html::meta_content(page_html, "og:url");
    }
    if page.title.is_none() {
        page.title = html::meta_content(page_html, "og:title");
    }
    if page.cover.is_none() {
        page.cover =
            html::meta_content(page_html, "og:image").filter(|url| url.starts_with("https://"));
    }
    if page.item_id.is_none() {
        page.item_id = page
            .canonical_url
            .as_deref()
            .and_then(extract_item_id)
            .or_else(|| extract_item_id(page_url));
    }
    if page.photo_slides.is_empty() {
        page.photo_slides = photo_slides_from_raw_html(page_html);
    }
    let lowered = page_html.to_ascii_lowercase();
    // Les libellés de connexion vivent aussi dans le bundle i18n de TikTok :
    // un marqueur textuel ne prouve une page de connexion que si la page n'a
    // livré aucun média exploitable.
    if page.is_empty()
        && AUTH_REQUIRED_MARKERS
            .iter()
            .any(|marker| lowered.contains(marker))
    {
        page.auth_required = true;
    }
    page.video_candidates
        .truncate(MAX_COLLECTED_VIDEO_CANDIDATES);
    page.audio_candidates.truncate(MAX_AUDIO_CANDIDATES);
    page.photo_slides.retain(|slide| !slide.is_empty());
    page.photo_slides.truncate(MAX_CAROUSEL_IMAGES);
    page
}

/// Extrait l'identifiant d'une publication depuis une URL TikTok.
pub fn extract_item_id(raw: &str) -> Option<String> {
    let path = url::Url::parse(raw.trim())
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_else(|_| raw.trim().to_string());
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() >= 2 {
        let marker = segments[segments.len() - 2];
        let candidate = segments[segments.len() - 1];
        if matches!(marker, "video" | "photo") && is_digits(candidate) {
            return Some(candidate.to_string());
        }
    }
    find_long_digit_run(raw)
}

fn find_long_digit_run(raw: &str) -> Option<String> {
    let mut current = String::new();
    for character in raw.chars() {
        if character.is_ascii_digit() {
            current.push(character);
        } else {
            if (15..=22).contains(&current.len()) {
                return Some(std::mem::take(&mut current));
            }
            current.clear();
        }
    }
    if (15..=22).contains(&current.len()) {
        Some(current)
    } else {
        None
    }
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
}

fn collect_video_candidates(value: &Value, out: &mut Vec<MediaCandidate>) {
    let mut urls = Vec::new();
    collect_video_urls(value, &mut urls, 0);
    // A hostile page can list thousands of URLs: bound the candidate list so
    // the dedupe scans stay linear enough, while leaving room for the short
    // H.264 variants that ordering later selects.
    for url in urls {
        if out.len() >= MAX_COLLECTED_VIDEO_CANDIDATES {
            break;
        }
        if url.starts_with("http") && !out.iter().any(|candidate| candidate.url == url) {
            out.push(MediaCandidate {
                url,
                kind: MediaKind::Video,
                mime: Some("video/mp4".to_string()),
                codec: None,
                width: None,
                height: None,
                session_cookies: Vec::new(),
            });
        }
    }
    fill_bitrate_metadata(value, out, 0);
}

/// Copies the codec and size of each `bitrateInfo` entry onto the
/// candidates its `PlayAddr` lists.
fn fill_bitrate_metadata(value: &Value, out: &mut Vec<MediaCandidate>, depth: usize) {
    if depth > 10 {
        return;
    }
    match value {
        Value::Object(map) => {
            for key in ["bitrateInfo", "bitrate_info"] {
                if let Some(Value::Array(entries)) = map.get(key) {
                    for entry in entries {
                        apply_bitrate_entry(entry, out);
                    }
                }
            }
            for child in map.values() {
                fill_bitrate_metadata(child, out, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                fill_bitrate_metadata(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Fills the missing codec and size of the URLs listed by one `bitrateInfo`
/// entry, adding the URLs that the plain traversal missed.
fn apply_bitrate_entry(entry: &Value, out: &mut Vec<MediaCandidate>) {
    let Value::Object(fields) = entry else {
        return;
    };
    let codec = ["CodecType", "codecType", "codec_type"]
        .into_iter()
        .find_map(|key| fields.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|codec| !codec.is_empty())
        .map(str::to_string);
    let Some(play_addr) = fields.get("PlayAddr").or_else(|| fields.get("playAddr")) else {
        return;
    };
    let side = |keys: [&str; 2]| {
        keys.into_iter()
            .find_map(|key| play_addr.get(key).and_then(Value::as_i64))
            .filter(|side| *side > 0)
    };
    let width = side(["Width", "width"]);
    let height = side(["Height", "height"]);
    let mut urls = Vec::new();
    for key in ["UrlList", "urlList", "url_list"] {
        if let Some(found) = play_addr.get(key) {
            urls_from_value(found, &mut urls);
        }
    }
    if urls.is_empty() {
        urls_from_value(play_addr, &mut urls);
    }
    for url in urls {
        if !url.starts_with("http") {
            continue;
        }
        if let Some(candidate) = out.iter_mut().find(|candidate| candidate.url == url) {
            if candidate.codec.is_none() {
                candidate.codec.clone_from(&codec);
            }
            if candidate.width.is_none() {
                candidate.width = width;
            }
            if candidate.height.is_none() {
                candidate.height = height;
            }
        } else if out.len() < MAX_COLLECTED_VIDEO_CANDIDATES {
            out.push(MediaCandidate {
                url,
                kind: MediaKind::Video,
                mime: Some("video/mp4".to_string()),
                codec: codec.clone(),
                width,
                height,
                session_cookies: Vec::new(),
            });
        }
    }
}

fn collect_video_urls(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 10 {
        return;
    }
    match value {
        Value::Object(map) => {
            // Les adresses `downloadAddr` servent la version filigranée
            // (logo TikTok + pseudo) : seules les adresses de lecture comptent.
            for key in ["playAddr", "play_addr", "playAddrStruct"] {
                if let Some(found) = map.get(key) {
                    urls_from_value(found, out);
                }
            }
            for key in ["bitrateInfo", "bitrate_info"] {
                if let Some(found) = map.get(key) {
                    collect_play_addrs(found, out, 0);
                }
            }
            for child in map.values() {
                collect_video_urls(child, out, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_video_urls(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn collect_play_addrs(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 6 {
        return;
    }
    match value {
        Value::Object(map) => {
            for key in ["PlayAddr", "playAddr", "urlList", "UrlList", "url_list"] {
                if let Some(found) = map.get(key) {
                    urls_from_value(found, out);
                }
            }
            for child in map.values() {
                collect_play_addrs(child, out, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_play_addrs(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn collect_audio_candidates(value: &Value, out: &mut Vec<MediaCandidate>) {
    let mut urls = Vec::new();
    collect_audio_urls(value, &mut urls, 0);
    for url in urls {
        if url.starts_with("http")
            && !out.iter().any(|candidate| candidate.url == url)
            && out.len() < MAX_AUDIO_CANDIDATES
        {
            out.push(MediaCandidate {
                url,
                kind: MediaKind::Audio,
                mime: Some("audio/mpeg".to_string()),
                codec: None,
                width: None,
                height: None,
                session_cookies: Vec::new(),
            });
        }
    }
}

fn collect_audio_urls(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 10 {
        return;
    }
    match value {
        Value::Object(map) => {
            for key in ["playUrl", "play_url", "musicUrl"] {
                if let Some(found) = map.get(key) {
                    urls_from_value(found, out);
                }
            }
            for child in map.values() {
                collect_audio_urls(child, out, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_audio_urls(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn collect_photo_slides(value: &Value, out: &mut Vec<Vec<MediaCandidate>>, depth: usize) {
    if depth > 10 {
        return;
    }
    match value {
        Value::Object(map) => {
            for key in ["displayImages", "display_images", "images", "imageList"] {
                if let Some(Value::Array(items)) = map.get(key) {
                    // Chaque entrée de la liste est une image du carrousel :
                    // elle forme sa propre slide avec ses URL candidates.
                    for item in items {
                        let mut urls = Vec::new();
                        urls_from_value(item, &mut urls);
                        let mut slide = Vec::new();
                        for url in urls {
                            if !url.starts_with("http") {
                                continue;
                            }
                            if slide
                                .iter()
                                .any(|candidate: &MediaCandidate| candidate.url == url)
                            {
                                continue;
                            }
                            slide.push(MediaCandidate {
                                mime: Some(infer_image_mime(&url).to_string()),
                                kind: MediaKind::Image,
                                url,
                                codec: None,
                                width: None,
                                height: None,
                                session_cookies: Vec::new(),
                            });
                        }
                        slide.truncate(MAX_CANDIDATES_PER_SLIDE);
                        if !slide.is_empty() && out.len() < MAX_CAROUSEL_IMAGES {
                            out.push(slide);
                        }
                    }
                }
            }
            for child in map.values() {
                collect_photo_slides(child, out, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_photo_slides(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn urls_from_value(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(url) => {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        Value::Array(array) => {
            for child in array {
                urls_from_value(child, out);
            }
        }
        Value::Object(map) => {
            for key in [
                "urlList",
                "url_list",
                "urls",
                "src",
                "url",
                "PlayAddr",
                "playAddr",
                "displayImage",
                "imageURL",
            ] {
                if let Some(child) = map.get(key) {
                    urls_from_value(child, out);
                }
            }
        }
        _ => {}
    }
}

/// Extrait les slides photo des URL brutes `~tplv-photomode-image` du HTML.
pub fn photo_slides_from_raw_html(page_html: &str) -> Vec<Vec<MediaCandidate>> {
    let Some(regex) = photo_url_regex() else {
        return Vec::new();
    };
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for matched in regex.find_iter(page_html) {
        let decoded = decode_raw_url(matched.as_str());
        let key = decorative_key(&decoded);
        match groups.iter_mut().find(|(known, _)| *known == key) {
            Some((_, urls)) => {
                if !urls.iter().any(|known| known == &decoded) {
                    urls.push(decoded);
                }
            }
            None => groups.push((key, vec![decoded])),
        }
    }
    groups
        .into_iter()
        .map(|(_, urls)| {
            urls.into_iter()
                .take(MAX_CANDIDATES_PER_SLIDE)
                .map(|url| MediaCandidate {
                    mime: Some(infer_image_mime(&url).to_string()),
                    kind: MediaKind::Image,
                    url,
                    codec: None,
                    width: None,
                    height: None,
                    session_cookies: Vec::new(),
                })
                .collect()
        })
        .filter(|slide: &Vec<MediaCandidate>| !slide.is_empty())
        .collect()
}

fn photo_url_regex() -> Option<&'static Regex> {
    PHOTO_URL_REGEX
        .get_or_init(|| {
            Regex::new(r#"https?:\\?/\\?/[^"'\s<>]+?~tplv-photomode-image\.(?:jpeg|jpg|png)(?:\?[^"'\s<>]*)?"#)
                .ok()
        })
        .as_ref()
}

fn decode_raw_url(raw: &str) -> String {
    let mut decoded = html::decode_json_escapes(raw);
    decoded = decoded.replace("\\/", "/");
    decoded = html::decode_html_entities(&decoded);
    decoded.replace("\\\\", "\\")
}

fn decorative_key(url: &str) -> String {
    let file_name = url
        .split('?')
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    file_name.split('~').next().unwrap_or(file_name).to_string()
}

fn infer_image_mime(url: &str) -> &'static str {
    let lowered = url.to_ascii_lowercase();
    if lowered.contains(".png") || lowered.contains("_png") {
        "image/png"
    } else if lowered.contains(".webp") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    find_key_depth(value, key, 0)
}

fn find_key_depth<'a>(value: &'a Value, key: &str, depth: usize) -> Option<&'a Value> {
    if depth > 12 {
        return None;
    }
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = find_key_depth(child, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(array) => {
            for child in array {
                if let Some(found) = find_key_depth(child, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn find_string(value: &Value, key: &str) -> Option<String> {
    find_key(value, key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn find_bool(value: &Value, key: &str) -> bool {
    find_key(value, key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn universal_page(payload: &str) -> String {
        format!(
            r#"<html><head><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{payload}</script></head><body></body></html>"#
        )
    }

    const VIDEO_PAYLOAD: &str = r#"{
        "__DEFAULT_SCOPE__": {
            "webapp.video-detail": {
                "itemInfo": {
                    "itemStruct": {
                        "id": "7311111111111111111",
                        "desc": "Un chat rigolo",
                        "createTime": "1700000000",
                        "author": {"uniqueId": "chat_officiel", "nickname": "Chat"},
                        "video": {
                            "downloadAddr": "https://v16.test/video.mp4?tag=1",
                            "playAddr": "https://v16.test/play.mp4",
                            "cover": "https://p16.test/cover.jpeg",
                            "originCover": "https://p16.test/origin.jpeg",
                            "bitrateInfo": [
                                {"PlayAddr": {"urlList": ["https://v16.test/hd.mp4"]}}
                            ]
                        },
                        "music": {"playUrl": "https://sf.test/music.mp3"}
                    }
                }
            }
        }
    }"#;

    const H264_PREFERENCE_PAYLOAD: &str = r#"{
        "__DEFAULT_SCOPE__": {
            "webapp.video-detail": {
                "itemInfo": {
                    "itemStruct": {
                        "id": "7311111111111111111",
                        "video": {
                            "playAddr": "https://v16.test/play.mp4",
                            "bitrateInfo": [
                                {
                                    "CodecType": "h265_hvc1",
                                    "PlayAddr": {
                                        "UrlList": ["https://v16.test/hevc1080.mp4"],
                                        "Height": 1920
                                    }
                                },
                                {
                                    "CodecType": "h265_hvc1",
                                    "PlayAddr": {
                                        "UrlList": ["https://v16.test/hevc540.mp4"],
                                        "Height": 1024
                                    }
                                },
                                {
                                    "CodecType": "h264",
                                    "PlayAddr": {
                                        "UrlList": ["https://v16.test/avc540.mp4"],
                                        "Height": 1024
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        }
    }"#;

    fn video_urls(page: &TikTokPage) -> Vec<&str> {
        page.video_candidates
            .iter()
            .map(|candidate| candidate.url.as_str())
            .collect()
    }

    #[test]
    fn prefers_h264_within_the_max_height() {
        let mut page = parse_page_html(
            &universal_page(H264_PREFERENCE_PAYLOAD),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        page.order_video_candidates(Some(1080));
        assert_eq!(
            video_urls(&page),
            [
                "https://v16.test/avc540.mp4",
                "https://v16.test/hevc540.mp4",
                "https://v16.test/play.mp4",
                "https://v16.test/hevc1080.mp4",
            ]
        );
        let avc = page
            .video_candidates
            .iter()
            .find(|candidate| candidate.url == "https://v16.test/avc540.mp4")
            .expect("the h264 candidate is collected");
        assert_eq!(avc.codec.as_deref(), Some("h264"));
        assert_eq!(avc.height, Some(1024));
    }

    /// Variants of a real vertical post: the only H.264 one is 720x1280.
    fn vertical_page(sizes: &[(&str, &str, &str)]) -> TikTokPage {
        let entries: Vec<String> = sizes
            .iter()
            .map(|(name, codec, size)| {
                format!(
                    r#"{{"CodecType":"{codec}","PlayAddr":{{"UrlList":["https://v16.test/{name}.mp4"],{size}}}}}"#
                )
            })
            .collect();
        let payload = format!(
            r#"{{"itemStruct":{{"video":{{"bitrateInfo":[{}]}}}}}}"#,
            entries.join(",")
        );
        parse_page_html(
            &universal_page(&payload),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        )
    }

    #[test]
    fn a_vertical_h264_variant_is_limited_by_its_short_side() {
        let mut page = vertical_page(&[
            ("hevc1080", "h265_hvc1", r#""Width":1080,"Height":1920"#),
            ("hevc540", "h265_hvc1", r#""Width":576,"Height":1024"#),
            ("avc720", "h264", r#""Width":720,"Height":1280"#),
        ]);
        page.order_video_candidates(Some(1080));
        assert_eq!(
            video_urls(&page),
            [
                "https://v16.test/avc720.mp4",
                "https://v16.test/hevc540.mp4",
                "https://v16.test/hevc1080.mp4",
            ]
        );
        assert_eq!(page.video_candidates[0].width, Some(720));
    }

    #[test]
    fn the_short_side_limit_is_inclusive_for_h264() {
        let mut page = vertical_page(&[
            ("avc1081", "h264", r#""Width":1081,"Height":1921"#),
            ("hevc1080", "h265_hvc1", r#""Width":1920,"Height":1080"#),
            ("hevc1081", "h265_hvc1", r#""Width":1920,"Height":1081"#),
            ("avc1080", "h264", r#""Width":1080,"Height":1920"#),
            ("wide1440", "h264", r#""Width":2560,"Height":1440"#),
        ]);
        page.order_video_candidates(Some(1080));
        assert_eq!(
            video_urls(&page),
            [
                "https://v16.test/avc1080.mp4",
                "https://v16.test/hevc1080.mp4",
                "https://v16.test/hevc1081.mp4",
                "https://v16.test/wide1440.mp4",
                "https://v16.test/avc1081.mp4",
            ]
        );
    }

    #[test]
    fn hostile_widths_are_unknown() {
        for width in ["0", "-5", "-9223372036854775808", r#""720""#] {
            let size = format!(r#""Width":{width},"Height":1280"#);
            let mut page = vertical_page(&[
                ("avc", "h264", &size),
                ("hevc", "h265_hvc1", r#""Width":576,"Height":1024"#),
            ]);
            page.order_video_candidates(Some(1080));
            assert_eq!(
                video_urls(&page),
                ["https://v16.test/hevc.mp4", "https://v16.test/avc.mp4"],
                "{width}"
            );
            assert_eq!(page.video_candidates[1].width, None, "{width}");
        }
    }

    #[test]
    fn the_width_fills_a_candidate_known_without_metadata() {
        let entry = serde_json::json!({
            "CodecType": "h264",
            "PlayAddr": {
                "UrlList": ["https://v16.test/0.mp4"],
                "Width": 720,
                "Height": 1280
            }
        });
        let mut out = vec![known_candidate(0)];
        apply_bitrate_entry(&entry, &mut out);
        assert_eq!(out[0].width, Some(720));
        // The first size seen is kept.
        let other = serde_json::json!({
            "PlayAddr": { "UrlList": ["https://v16.test/0.mp4"], "width": 360 }
        });
        apply_bitrate_entry(&other, &mut out);
        assert_eq!(out[0].width, Some(720));
        // Merging two pages fills it the same way.
        let mut target = vec![known_candidate(0)];
        push_candidates(&mut target, out);
        assert_eq!(target[0].width, Some(720));
        let mut narrower = known_candidate(0);
        narrower.width = Some(360);
        push_candidates(&mut target, vec![narrower]);
        assert_eq!(target[0].width, Some(720));
    }

    #[test]
    fn without_a_limit_h264_still_comes_first() {
        let mut page = parse_page_html(
            &universal_page(H264_PREFERENCE_PAYLOAD),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        page.order_video_candidates(None);
        assert_eq!(
            video_urls(&page),
            [
                "https://v16.test/avc540.mp4",
                "https://v16.test/hevc1080.mp4",
                "https://v16.test/hevc540.mp4",
                "https://v16.test/play.mp4",
            ]
        );
    }

    #[test]
    fn cap_keeps_the_short_h264_variants_under_a_low_limit() {
        let mut entries = Vec::new();
        for index in 0..9 {
            entries.push(format!(
                r#"{{"CodecType":"h264","PlayAddr":{{"UrlList":["https://v16.test/tall{index}.mp4"],"Height":1024}}}}"#
            ));
        }
        for index in 0..2 {
            entries.push(format!(
                r#"{{"CodecType":"h264","PlayAddr":{{"UrlList":["https://v16.test/short{index}.mp4"],"Height":720}}}}"#
            ));
        }
        let payload = format!(
            r#"{{"itemStruct":{{"video":{{"bitrateInfo":[{}]}}}}}}"#,
            entries.join(",")
        );
        let mut page = parse_page_html(
            &universal_page(&payload),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        page.order_video_candidates(Some(720));
        let urls = video_urls(&page);
        assert_eq!(urls.len(), 8);
        assert_eq!(urls[0], "https://v16.test/short0.mp4");
        assert_eq!(urls[1], "https://v16.test/short1.mp4");
    }

    #[test]
    fn collection_is_bounded() {
        let entries: Vec<String> = (0..200)
            .map(|index| {
                format!(
                    r#"{{"CodecType":"h264","PlayAddr":{{"UrlList":["https://v16.test/v{index}.mp4"],"Height":1024}}}}"#
                )
            })
            .collect();
        let payload = format!(
            r#"{{"itemStruct":{{"video":{{"bitrateInfo":[{}]}}}}}}"#,
            entries.join(",")
        );
        let page = parse_page_html(
            &universal_page(&payload),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        assert!(page.video_candidates.len() <= MAX_COLLECTED_VIDEO_CANDIDATES);
    }

    #[test]
    fn a_full_list_takes_no_new_bitrate_candidate() {
        let entry = serde_json::json!({
            "PlayAddr": { "UrlList": ["https://v16.test/new.mp4"] }
        });
        for (known, expected) in [(0, 1), (63, 64), (64, 64)] {
            let mut out: Vec<MediaCandidate> = (0..known).map(known_candidate).collect();
            apply_bitrate_entry(&entry, &mut out);
            assert_eq!(out.len(), expected, "{known} known");
        }
    }

    fn known_candidate(index: usize) -> MediaCandidate {
        MediaCandidate {
            url: format!("https://v16.test/{index}.mp4"),
            kind: MediaKind::Video,
            mime: None,
            codec: None,
            width: None,
            height: None,
            session_cookies: Vec::new(),
        }
    }

    #[test]
    fn bitrate_metadata_is_read_down_to_ten_levels() {
        for in_arrays in [false, true] {
            for (depth, found) in [(0, true), (10, true), (11, false)] {
                let mut value = serde_json::json!({
                    "bitrateInfo": [{
                        "CodecType": "h264",
                        "PlayAddr": { "UrlList": ["https://v16.test/0.mp4"] }
                    }]
                });
                for _ in 0..depth {
                    value = if in_arrays {
                        serde_json::json!([value])
                    } else {
                        serde_json::json!({ "child": value })
                    };
                }
                let mut out = vec![known_candidate(0)];
                fill_bitrate_metadata(&value, &mut out, 0);
                assert_eq!(
                    out[0].codec.is_some(),
                    found,
                    "depth {depth}, arrays {in_arrays}"
                );
            }
        }
    }

    #[test]
    fn the_slides_of_a_photo_post_are_found_at_any_place() {
        let payload = serde_json::json!({
            "items": [{"imagePost": {"images": [
                {"imageURL": {"urlList": [
                    "https://p16.test/a.jpeg",
                    "https://p19.test/a.jpeg",
                    "https://p16.test/a.jpeg",
                    "blob:nothing"
                ]}},
                {"imageURL": {"urlList": ["https://p16.test/b.jpeg"]}},
                {"imageURL": {"urlList": []}}
            ]}}]
        });
        let mut slides = Vec::new();
        collect_photo_slides(&payload, &mut slides, 0);
        let urls: Vec<Vec<&str>> = slides
            .iter()
            .map(|slide| slide.iter().map(|image| image.url.as_str()).collect())
            .collect();
        assert_eq!(
            urls,
            [
                vec!["https://p16.test/a.jpeg", "https://p19.test/a.jpeg"],
                vec!["https://p16.test/b.jpeg"],
            ]
        );
    }

    #[test]
    fn merging_pages_keeps_their_slides() {
        let page = |url: usize| TikTokPage {
            photo_slides: vec![vec![known_candidate(url)]],
            ..TikTokPage::default()
        };
        let mut merged = page(1);
        merged.merge(page(2));
        assert_eq!(merged.photo_slides.len(), 2);
    }

    #[test]
    fn hostile_heights_are_unknown() {
        let payload = r#"{
            "itemStruct": {
                "video": {
                    "bitrateInfo": [
                        {"CodecType": "h264", "PlayAddr": {"UrlList": ["https://v16.test/zero.mp4"], "Height": 0}},
                        {"CodecType": "h264", "PlayAddr": {"UrlList": ["https://v16.test/negative.mp4"], "Height": -5}},
                        {"CodecType": "h264", "PlayAddr": {"UrlList": ["https://v16.test/min.mp4"], "Height": -9223372036854775808}},
                        {"CodecType": "h264", "PlayAddr": {"UrlList": ["https://v16.test/known.mp4"], "Height": 1024}}
                    ]
                }
            }
        }"#;
        let mut page = parse_page_html(
            &universal_page(payload),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        for url in [
            "https://v16.test/zero.mp4",
            "https://v16.test/negative.mp4",
            "https://v16.test/min.mp4",
        ] {
            let candidate = page
                .video_candidates
                .iter()
                .find(|candidate| candidate.url == url)
                .expect("the hostile-height candidate is collected");
            assert_eq!(candidate.height, None);
        }
        page.order_video_candidates(None);
        assert_eq!(
            video_urls(&page),
            [
                "https://v16.test/known.mp4",
                "https://v16.test/zero.mp4",
                "https://v16.test/negative.mp4",
                "https://v16.test/min.mp4",
            ]
        );
    }

    #[test]
    fn merge_fills_missing_codec_and_height() {
        let main_url = "https://www.tiktok.com/@a/video/7311111111111111111";
        let mut main = parse_page_html(
            &universal_page(
                r#"{"itemStruct":{"id":"7311111111111111111","video":{"playAddr":"https://v16.test/shared.mp4"}}}"#,
            ),
            main_url,
        );
        let embedded = parse_page_html(
            &universal_page(
                r#"{"itemStruct":{"id":"7311111111111111111","video":{"bitrateInfo":[{"CodecType":"h264","PlayAddr":{"UrlList":["https://v16.test/shared.mp4"],"Height":1024}}]}}}"#,
            ),
            "https://www.tiktok.com/embed/v2/7311111111111111111",
        );
        main.merge(embedded);
        assert_eq!(main.video_candidates.len(), 1);
        assert_eq!(main.video_candidates[0].codec.as_deref(), Some("h264"));
        assert_eq!(main.video_candidates[0].height, Some(1024));
    }

    #[test]
    fn fills_missing_codec_and_height_from_bitrate_info() {
        let payload = r#"{
            "itemStruct": {
                "video": {
                    "playAddr": "https://v16.test/shared.mp4",
                    "bitrateInfo": [
                        {
                            "CodecType": "h264",
                            "PlayAddr": {
                                "UrlList": ["https://v16.test/shared.mp4"],
                                "Height": 1024
                            }
                        }
                    ]
                }
            }
        }"#;
        let page = parse_page_html(
            &universal_page(payload),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        assert_eq!(page.video_candidates.len(), 1);
        assert_eq!(page.video_candidates[0].codec.as_deref(), Some("h264"));
        assert_eq!(page.video_candidates[0].height, Some(1024));
    }

    #[test]
    fn parses_video_page_payload() {
        let page = parse_page_html(
            &universal_page(VIDEO_PAYLOAD),
            "https://www.tiktok.com/@chat_officiel/video/7311111111111111111",
        );
        assert_eq!(page.title.as_deref(), Some("Un chat rigolo"));
        assert_eq!(page.author.as_deref(), Some("chat_officiel"));
        assert_eq!(page.item_id.as_deref(), Some("7311111111111111111"));
        // `downloadAddr` porte le filigrane TikTok : jamais candidat.
        let urls: Vec<&str> = page
            .video_candidates
            .iter()
            .map(|candidate| candidate.url.as_str())
            .collect();
        assert_eq!(
            urls,
            ["https://v16.test/play.mp4", "https://v16.test/hd.mp4"]
        );
        assert_eq!(page.audio_candidates.len(), 1);
        assert_eq!(page.cover.as_deref(), Some("https://p16.test/origin.jpeg"));
        assert!(!page.auth_required);
        assert!(!page.should_build_carousel());
    }

    #[test]
    fn parses_photo_slides() {
        let payload = r#"{
            "itemStruct": {
                "id": "7312222222222222222",
                "desc": "Carrousel",
                "author": {"uniqueId": "photos"},
                "imagePost": {"displayImages": [
                    {"urlList": ["https://p16.test/a~tplv-photomode-image.jpeg?x=1"]},
                    {"urlList": ["https://p16.test/b~tplv-photomode-image.jpeg"]},
                    {"urlList": ["https://p16.test/c~tplv-photomode-image.png"]}
                ]},
                "music": {"playUrl": "https://sf.test/m.mp3"}
            }
        }"#;
        let page = parse_page_html(
            &universal_page(payload),
            "https://www.tiktok.com/@photos/photo/7312222222222222222",
        );
        assert_eq!(page.photo_slides.len(), 3);
        assert_eq!(page.photo_slides[0].len(), 1);
        assert_eq!(page.photo_slides[2][0].mime.as_deref(), Some("image/png"));
        assert!(page.should_build_carousel());
    }

    #[test]
    fn falls_back_to_raw_html_photo_urls() {
        let html_page = r#"<html><body><script>
            var a = "https:\/\/p16.test\/x1~tplv-photomode-image.jpeg?a=1\u0026b=2";
            var b = "https://p16.test/x2~tplv-photomode-image.jpeg?c=3";
            var c = "https://p16.test/y1~tplv-photomode-image.jpeg";
        </script></body></html>"#;
        let slides = photo_slides_from_raw_html(html_page);
        assert_eq!(slides.len(), 3);
        let all: Vec<&str> = slides
            .iter()
            .flat_map(|slide| slide.iter().map(|candidate| candidate.url.as_str()))
            .collect();
        assert!(all
            .iter()
            .any(|url| url.contains("x1~tplv") && url.contains("&b=2")));
        assert!(all
            .iter()
            .any(|url| url == &"https://p16.test/x2~tplv-photomode-image.jpeg?c=3"));
        assert!(photo_slides_from_raw_html("<html></html>").is_empty());
    }

    #[test]
    fn detects_auth_required_pages() {
        let page = parse_page_html(
            "<html><body>Log in to TikTok to continue</body></html>",
            "https://www.tiktok.com/@x/video/1",
        );
        assert!(page.auth_required);
        let private_page = parse_page_html(
            &universal_page(r#"{"itemStruct":{"privateItem":true,"id":"1"}}"#),
            "https://www.tiktok.com/@x/video/1",
        );
        assert!(private_page.auth_required);
    }

    #[test]
    fn extracts_item_ids() {
        assert_eq!(
            extract_item_id("https://www.tiktok.com/@a/video/7311111111111111111"),
            Some("7311111111111111111".to_string())
        );
        assert_eq!(
            extract_item_id("https://www.tiktok.com/@a/photo/7311111111111111111/"),
            Some("7311111111111111111".to_string())
        );
        assert_eq!(
            extract_item_id("https://www.tiktok.com/embed/v2/7311111111111111111"),
            Some("7311111111111111111".to_string())
        );
        assert_eq!(extract_item_id("https://www.tiktok.com/@a"), None);
        assert_eq!(extract_item_id("pas une url"), None);
    }

    #[test]
    fn builds_urls_and_headers() {
        assert_eq!(
            build_embed_url("123"),
            "https://www.tiktok.com/embed/v2/123"
        );
        let oembed = build_oembed_url("https://www.tiktok.com/@a/video/1");
        assert!(oembed.starts_with("https://www.tiktok.com/oembed?url="));
        assert!(oembed.contains("%40a"));
    }

    #[test]
    fn reads_session_cookies_from_set_cookie_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            "set-cookie",
            "tt_chain_token=abc; Path=/; Domain=.tiktok.com; HttpOnly"
                .parse()
                .unwrap(),
        );
        headers.append("set-cookie", "ttwid=1%7Cxyz; Max-Age=3600".parse().unwrap());
        headers.append("set-cookie", "broken".parse().unwrap());
        assert_eq!(
            session_cookies_from_headers(&headers),
            vec![
                ("tt_chain_token".to_string(), "abc".to_string()),
                ("ttwid".to_string(), "1%7Cxyz".to_string()),
            ]
        );
    }

    fn candidate(url: &str, cookies: &[(&str, &str)]) -> MediaCandidate {
        MediaCandidate {
            url: url.to_string(),
            kind: MediaKind::Video,
            mime: Some("video/mp4".to_string()),
            codec: None,
            width: None,
            height: None,
            session_cookies: cookies
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
        }
    }

    #[test]
    fn media_headers_send_candidate_cookies_and_referer() {
        let config =
            MediaConfig::from_pairs([("TIKTOK_COOKIE", "sessionid=s; tt_chain_token=old")]);
        let page = TikTokPage {
            canonical_url: Some("https://www.tiktok.com/@a/video/1".to_string()),
            ..TikTokPage::default()
        };
        let fresh = candidate("https://v16.test/play.mp4", &[("tt_chain_token", "fresh")]);
        let headers = media_headers(&config, &page, &fresh);
        let get = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(get("Referer"), Some("https://www.tiktok.com/@a/video/1"));
        assert_eq!(get("Cookie"), Some("sessionid=s; tt_chain_token=fresh"));
        assert!(get("User-Agent").is_some());

        let anonymous = media_headers(
            &MediaConfig::default(),
            &TikTokPage::default(),
            &candidate("https://v16.test/x.mp4", &[]),
        );
        assert!(!anonymous.iter().any(|(key, _)| key == "Cookie"));
        assert!(anonymous
            .iter()
            .any(|(key, value)| key == "Referer" && value == TIKTOK_REFERER));
    }

    #[test]
    fn candidates_keep_the_cookies_of_the_response_that_signed_them() {
        let main_url = "https://www.tiktok.com/@a/video/7311111111111111111";
        let mut main = parse_page_html(&universal_page(VIDEO_PAYLOAD), main_url);
        main.attach_session_cookies(vec![("tt_chain_token".to_string(), "main".to_string())]);
        let mut embedded = parse_page_html(
            &universal_page(
                r#"{"itemStruct":{"id":"7311111111111111111","video":{"playAddr":"https://v16.test/embed.mp4"}}}"#,
            ),
            "https://www.tiktok.com/embed/v2/7311111111111111111",
        );
        embedded.attach_session_cookies(vec![("tt_chain_token".to_string(), "embed".to_string())]);
        main.merge(embedded);
        assert_eq!(main.video_candidates.len(), 3);
        // La réponse principale a signé ses deux URL avec `main` ; l'URL de
        // la page embed garde le jeton de la page embed.
        assert_eq!(
            main.video_candidates[0].session_cookies,
            vec![("tt_chain_token".to_string(), "main".to_string())]
        );
        assert_eq!(
            main.video_candidates[1].session_cookies,
            vec![("tt_chain_token".to_string(), "main".to_string())]
        );
        assert_eq!(
            main.video_candidates[2].session_cookies,
            vec![("tt_chain_token".to_string(), "embed".to_string())]
        );
        let cookie_for = |candidate: &MediaCandidate| {
            media_headers(&MediaConfig::default(), &main, candidate)
                .into_iter()
                .find(|(name, _)| name == "Cookie")
                .map(|(_, value)| value)
        };
        assert_eq!(
            cookie_for(&main.video_candidates[0]).as_deref(),
            Some("tt_chain_token=main")
        );
        assert_eq!(
            cookie_for(&main.video_candidates[2]).as_deref(),
            Some("tt_chain_token=embed")
        );
    }

    #[test]
    fn detects_a_complete_anonymous_session() {
        let mut page = parse_page_html(
            &universal_page(VIDEO_PAYLOAD),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        assert!(!page.has_session_cookie("ttwid"));
        page.attach_session_cookies(vec![
            ("ttwid".to_string(), "device".to_string()),
            ("tt_chain_token".to_string(), "token".to_string()),
        ]);
        assert!(page.has_session_cookie("ttwid"));
        assert!(page.has_session_cookie("tt_chain_token"));
        assert!(!page.has_session_cookie("msToken"));

        let empty = TikTokPage::default();
        assert!(!empty.has_session_cookie("ttwid"));

        let mut empty_value = parse_page_html(
            &universal_page(VIDEO_PAYLOAD),
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        empty_value.attach_session_cookies(vec![("ttwid".to_string(), String::new())]);
        assert!(!empty_value.has_session_cookie("ttwid"));
    }

    #[test]
    fn login_labels_do_not_flag_a_page_that_served_media() {
        let with_label = universal_page(VIDEO_PAYLOAD)
            .replace("</body>", "<div>Connecte-toi à TikTok</div></body>");
        let page = parse_page_html(
            &with_label,
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        assert!(!page.auth_required);
        assert!(!page.video_candidates.is_empty());

        let wall = parse_page_html(
            "<html><body>Connecte-toi à TikTok pour continuer</body></html>",
            "https://www.tiktok.com/@a/video/7311111111111111111",
        );
        assert!(wall.auth_required);
        assert!(wall.is_empty());
    }

    #[test]
    fn appends_cookies_to_the_existing_header() {
        let mut headers = vec![("User-Agent".to_string(), "ua".to_string())];
        append_cookie(&mut headers, "ttwid", "device");
        append_cookie(&mut headers, "msToken", "token");
        assert_eq!(
            headers,
            vec![
                ("User-Agent".to_string(), "ua".to_string()),
                (
                    "Cookie".to_string(),
                    "ttwid=device; msToken=token".to_string()
                ),
            ]
        );

        let mut with_session = vec![("Cookie".to_string(), "sessionid=s".to_string())];
        append_cookie(&mut with_session, "ttwid", "device");
        assert_eq!(
            with_session,
            vec![(
                "Cookie".to_string(),
                "sessionid=s; ttwid=device".to_string()
            )]
        );
    }

    #[test]
    fn empty_page_merges_embed_data() {
        let mut page = TikTokPage::default();
        let mut embedded = parse_page_html(
            &universal_page(VIDEO_PAYLOAD),
            "https://www.tiktok.com/embed/v2/7311111111111111111",
        );
        embedded.auth_required = false;
        page.merge(embedded);
        assert_eq!(page.video_candidates.len(), 2);
        assert_eq!(page.item_id.as_deref(), Some("7311111111111111111"));
    }

    #[test]
    fn converts_photo_urls_to_video_urls() {
        assert_eq!(
            photo_to_video_url("https://www.tiktok.com/@chat_officiel/photo/7312222222222222222"),
            Some("https://www.tiktok.com/@chat_officiel/video/7312222222222222222".to_string())
        );
        assert_eq!(
            photo_to_video_url(
                "https://www.tiktok.com/@chat_officiel/photo/7312222222222222222?is_from_webapp=1"
            ),
            Some("https://www.tiktok.com/@chat_officiel/video/7312222222222222222".to_string())
        );
        assert_eq!(
            photo_to_video_url("https://www.tiktok.com/@chat_officiel/video/7312222222222222222"),
            None
        );
        assert_eq!(
            photo_to_video_url("https://www.tiktok.com/@chat_officiel/gallery/7312222222222222222"),
            None
        );
    }
}
