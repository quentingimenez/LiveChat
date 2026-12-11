//! Téléchargement des sources média : HTTP streaming borné, `yt-dlp`, et
//! assemblage des carrousels TikTok.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lc_domain::MediaKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{
    MediaConfig, BYTES_PER_MB, TIKTOK_VISUAL_YTDLP_FORMAT, YOUTUBE_RELAXED_YTDLP_FORMAT,
};
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::guard;
use crate::http;
use crate::process;
use crate::resolve::tenor;
use crate::resolve::tiktok;
use crate::resolve::twitter;
use crate::source::{
    classify_source, extension_from_mime, is_tiktok_music_url, is_tiktok_url, is_youtube_url,
    kind_from_mime, kind_from_url, mime_from_extension, tiktok_comment_id, tiktok_post_kind,
    tweet_status_id, MediaSource, SourceKind,
};
use crate::storage::MediaStorage;
use crate::tiktok_comment;
use crate::transcode;
use crate::translate;
use crate::tweet_card::{self, CardVideoTarget, TweetCardContent};
use crate::tweet_card_video;
use crate::web;

static DOWNLOAD_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Résultat d'un téléchargement (fichier local prêt à être normalisé).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadResult {
    /// Chemin du fichier téléchargé.
    pub path: PathBuf,
    /// Type de média déduit du contenu.
    pub kind: Option<MediaKind>,
    /// Type MIME annoncé, si connu.
    pub mime: Option<String>,
    /// Taille du fichier en octets.
    pub size_bytes: u64,
    /// URL source effectivement téléchargée.
    pub source_url: String,
    /// Titre de la source annoncé pendant le téléchargement : page Open Graph
    /// pour une page web, sortie `yt-dlp` pour les sources qu'il extrait.
    pub title: Option<String>,
    /// Nombre de caractères visibles quand le téléchargement est une carte
    /// texte (tweet) : texte principal et tweet cité. Sert à calculer la durée
    /// d'affichage sans dépendre du titre tronqué à
    /// [`crate::title::TITLE_MAX_CHARS`].
    pub text_chars: Option<usize>,
}

/// Options de lancement de `yt-dlp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YtdlpOptions {
    /// Sélecteur de format explicite.
    pub format_override: Option<String>,
    /// Client YouTube forcé (`android`, …).
    pub youtube_player_client: Option<String>,
    /// Ajoute le cookie YouTube configuré (repli après un échec
    /// d'authentification uniquement).
    pub use_youtube_cookie: bool,
    /// Fusionner la sortie en MP4.
    pub merge: bool,
}

impl Default for YtdlpOptions {
    fn default() -> Self {
        Self {
            format_override: None,
            youtube_player_client: None,
            use_youtube_cookie: false,
            merge: true,
        }
    }
}

/// Télécharge une source selon sa nature.
pub async fn download_source(
    source: &MediaSource,
    resolved: Option<&crate::resolve::ResolvedMedia>,
    config: &MediaConfig,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    ensure_download_allowed(source).await?;
    match source.source_kind {
        SourceKind::YouTube => download_youtube(config, &source.canonical_url, temp_dir).await,
        SourceKind::TikTok => download_tiktok(source, config, temp_dir).await,
        SourceKind::Twitter => download_twitter(source, resolved, config, temp_dir).await,
        SourceKind::Tenor => download_tenor(source, resolved, config, temp_dir).await,
        SourceKind::LocalFile => Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "les sources locales (file:) sont refusées par la politique média",
        )),
        SourceKind::Gtts => Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "la source gtts n'est pas prise en charge par lc-media (Phase 5b)",
        )),
        SourceKind::DirectMedia | SourceKind::Unknown => {
            download_web(source, config, temp_dir).await
        }
    }
}

/// Refuse les sources locales et valide la cible réseau (garde SSRF).
async fn ensure_download_allowed(source: &MediaSource) -> MediaResult<()> {
    match source.source_kind {
        SourceKind::LocalFile => Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "les sources locales (file:) sont refusées par la politique média",
        )),
        SourceKind::Gtts => Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "la synthèse vocale gtts: n'est pas prise en charge par le pipeline média",
        )),
        SourceKind::Unknown => Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            format!("source média non supportée : {}", source.canonical_url),
        )),
        SourceKind::YouTube
        | SourceKind::TikTok
        | SourceKind::Twitter
        | SourceKind::Tenor
        | SourceKind::DirectMedia => {
            guard::validate_target(&source.canonical_url).await?;
            Ok(())
        }
    }
}

/// Choisit l'erreur à remonter quand la page HTML n'a livré aucun média et que
/// `yt-dlp` a échoué : à priorité égale, l'échec de `yt-dlp` est plus utile que
/// « page HTML », car il explique pourquoi le repli n'a rien produit.
fn web_fallback_error(page_error: MediaError, ytdlp_error: MediaError) -> MediaError {
    ytdlp_error.most_relevant(page_error)
}

/// Télécharge une URL web inconnue : fichier direct, média Open Graph, puis
/// `yt-dlp` pour les hôtes de médias connus.
///
/// La première requête sert à la fois à télécharger un fichier direct et à lire
/// la page quand elle répond du HTML : une page Giphy coûte une requête, pas
/// deux. Les candidats Open Graph sont ensuite essayés dans l'ordre du parseur
/// (vidéo avant image), et `yt-dlp` ne prend le relais que si aucun ne donne un
/// fichier — c'est le cas des lecteurs HTML comme Vimeo.
async fn download_web(
    source: &MediaSource,
    config: &MediaConfig,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    let page_url = source.canonical_url.as_str();
    let (body, status) = match download_http_response(config, page_url, temp_dir, &[]).await? {
        DirectResponse::Media(download) => return Ok(download),
        DirectResponse::Html { body, status, .. } => (body, status),
    };
    let page = web::parse_page(&body);
    let mut last_error: Option<MediaError> = None;
    for candidate in &page.media {
        match download_http(config, &candidate.url, temp_dir, &[]).await {
            Ok(mut download) => {
                if download.title.is_none() {
                    download.title = page.title.clone();
                }
                return Ok(download);
            }
            Err(error) => {
                if error.is(MediaErrorCode::FileTooLarge) {
                    return Err(error);
                }
                last_error = Some(match last_error {
                    Some(previous) => previous.most_relevant(error),
                    None => error,
                });
            }
        }
    }

    let page_error = match last_error {
        Some(error) => error.most_relevant(html_page_error(status)),
        None => html_page_error(status),
    };
    if !web::allows_ytdlp_fallback(page_url) {
        return Err(page_error);
    }
    match download_with_ytdlp(config, page_url, temp_dir, &YtdlpOptions::default()).await {
        Ok(mut download) => {
            if download.title.is_none() {
                download.title = page.title.clone();
            }
            Ok(download)
        }
        // À priorité égale, l'échec de `yt-dlp` est plus utile que « page HTML » :
        // c'est lui qui explique pourquoi le repli n'a pas produit de média.
        Err(error) => Err(web_fallback_error(page_error, error)),
    }
}

/// Télécharge le média d'un tweet : la carte du tweet (texte, photos ou vidéo,
/// tweet cité compris), avec repli sur la vidéo brute puis `yt-dlp`.
///
/// `yt-dlp` n'est appelé qu'en dernier recours, quand aucune variante vidéo n'a
/// pu être téléchargée (payload indisponible ou flux inaccessibles) : il ne
/// sait ni télécharger une photo ni rendre une carte.
async fn download_twitter(
    source: &MediaSource,
    resolved: Option<&crate::resolve::ResolvedMedia>,
    config: &MediaConfig,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    // 1. Le payload de syndication vient du résolveur : le relire ici coûtait
    //    une requête réseau (~169 ms) à chaque tweet.
    let resolved_payload = resolved.and_then(|resolved| resolved.syndication.clone());
    let payload = match resolved_payload {
        Some(value) => Some(value),
        None => match tweet_status_id(&source.canonical_url) {
            Some(status_id) => twitter::fetch_syndication_payload(config, &status_id).await,
            None => None,
        },
    };
    if let Some(value) = payload.as_ref() {
        let variants = twitter::tweet_video_variants(value);
        let has_video = !variants.is_empty();
        let video = match twitter::pick_variant(&variants) {
            Some(best) => match download_http(config, &best.url, temp_dir, &[]).await {
                Ok(download) => Some(download),
                Err(error) => {
                    tracing::debug!(url = %best.url, "téléchargement de la vidéo du tweet échoué : {error}");
                    None
                }
            },
            None => None,
        };
        if has_video && video.is_none() {
            tracing::debug!("vidéo du tweet inaccessible, repli yt-dlp");
        } else {
            match download_tweet_card(
                value,
                config,
                temp_dir,
                &source.canonical_url,
                video.as_ref(),
            )
            .await
            {
                Ok(download) => return Ok(download),
                Err(error) => {
                    tracing::debug!("rendu de la carte tweet impossible : {error}");
                    if let Some(video) = video {
                        return Ok(video);
                    }
                    if let Some(photo) = twitter::tweet_photos(value).first() {
                        return download_tweet_photo(config, &photo.source_url, temp_dir).await;
                    }
                }
            }
        }
    }
    // 2. Média déjà annoncé par le résolveur (vidéo).
    if let Some(media_url) = resolved.and_then(|resolved| resolved.media_url.clone()) {
        match download_http(config, &media_url, temp_dir, &[]).await {
            Ok(download) => return Ok(download),
            Err(error) => {
                tracing::debug!(%media_url, "téléchargement direct du tweet échoué : {error}");
            }
        }
    }
    // 3. Vidéo dont aucune variante n'a pu être téléchargée, ou payload
    //    indisponible : comportement historique (yt-dlp sait télécharger une
    //    vidéo).
    tracing::debug!(
        source = %source.canonical_url,
        "aucun média du tweet téléchargeable directement, repli yt-dlp"
    );
    let options = YtdlpOptions::default();
    download_with_ytdlp(config, &source.canonical_url, temp_dir, &options).await
}

/// Télécharge le média d'une page Tenor : le MP4 annoncé par la page, puis le
/// GIF quand le MP4 est absent ou inaccessible.
///
/// Le résolveur a déjà lu la page ; si son URL a échoué (CDN, expiration), la
/// page est relue une fois pour récupérer les URLs courantes.
async fn download_tenor(
    source: &MediaSource,
    resolved: Option<&crate::resolve::ResolvedMedia>,
    config: &MediaConfig,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    let mut tried: Vec<String> = Vec::new();
    let mut primary_error: Option<MediaError> = None;
    if let Some(media_url) = resolved.and_then(|resolved| resolved.media_url.as_deref()) {
        tried.push(media_url.to_string());
        match download_http(config, media_url, temp_dir, &[]).await {
            Ok(download) => return Ok(download),
            Err(error) => {
                tracing::debug!(
                    url = media_url,
                    "média Tenor annoncé inaccessible : {error}"
                );
                primary_error = Some(error);
            }
        }
    }
    let page = match tenor::fetch_tenor_page(config, &source.canonical_url).await {
        Ok(page) => page,
        // L'échec du média annoncé explique mieux le problème qu'une relecture
        // de page qui échoue pour la même raison réseau.
        Err(error) => return Err(primary_error.unwrap_or(error)),
    };
    for media_url in page.media_urls() {
        if tried.iter().any(|candidate| candidate == media_url) {
            continue;
        }
        match download_http(config, media_url, temp_dir, &[]).await {
            Ok(download) => return Ok(download),
            Err(error) => {
                tracing::debug!(url = media_url, "média Tenor inaccessible : {error}");
                if primary_error.is_none() {
                    primary_error = Some(error);
                }
            }
        }
    }
    Err(primary_error.unwrap_or_else(|| {
        MediaError::new(
            MediaErrorCode::MediaNotFound,
            "la page Tenor ne contient aucun média téléchargeable",
        )
    }))
}

/// Télécharge une photo de tweet en taille originale, repli sur l'URL nue.
async fn download_tweet_photo(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    let original = twitter::photo_original_url(url);
    if original != url {
        match download_http(config, &original, temp_dir, &[]).await {
            Ok(download) => return Ok(download),
            Err(error) => {
                tracing::debug!(
                    url = %original,
                    "photo de tweet en taille originale indisponible : {error}"
                );
            }
        }
    }
    download_http(config, url, temp_dir, &[]).await
}

/// Contenu d'une carte tweet prêt à rendre, sans ses vidéos : texte traduit,
/// avatar, photos, images du tweet cité et du tweet parent d'une réponse.
///
/// Partagé par le téléchargement complet et le flux progressif, qui rendent la
/// même carte.
pub(crate) async fn prepare_tweet_card_content(
    value: &serde_json::Value,
    config: &MediaConfig,
    temp_dir: &Path,
) -> TweetCardContent {
    let mut content = twitter::tweet_card_content(value);
    translate::localize_tweet_card(config, &mut content).await;
    content.avatar = download_tweet_avatar(config, value, temp_dir).await;
    for (index, photo) in content.photos.iter_mut().enumerate() {
        photo.data = download_tweet_photo_png(
            config,
            &photo.source_url,
            temp_dir,
            &format!("tweet-photo-{index}"),
        )
        .await;
    }
    if let Some(quoted) = content.quoted.as_mut() {
        for (index, image) in quoted.images.iter_mut().enumerate() {
            image.data = download_tweet_photo_png(
                config,
                &image.source_url,
                temp_dir,
                &format!("tweet-quote-{index}"),
            )
            .await;
        }
    }
    if let Some(parent) = content.reply_parent.as_mut() {
        for (index, image) in parent.images.iter_mut().enumerate() {
            // Échec non bloquant : l'image est ignorée par le rendu.
            image.data = download_tweet_photo_png(
                config,
                &image.source_url,
                temp_dir,
                &format!("tweet-reply-{index}"),
            )
            .await;
        }
    }
    content
}

/// Rend la carte d'un tweet (texte, photos, vidéo, tweet cité) et l'écrit dans
/// le dossier temporaire : PNG seul, ou MP4 quand une vidéo est incrustée.
async fn download_tweet_card(
    value: &serde_json::Value,
    config: &MediaConfig,
    temp_dir: &Path,
    canonical_url: &str,
    parent_video: Option<&DownloadResult>,
) -> MediaResult<DownloadResult> {
    let mut content = prepare_tweet_card_content(value, config, temp_dir).await;
    if parent_video.is_none() {
        // Aucune vidéo téléchargée : pas de zone noire dans la carte.
        content.video = None;
    }
    let mut quoted_video: Option<PathBuf> = None;
    if let Some(quoted) = content.quoted.as_mut() {
        if quoted.video.is_some() {
            quoted_video = download_tweet_quoted_video(value, config, temp_dir).await;
            if quoted_video.is_none() {
                // Vidéo citée inaccessible : le bloc garde ses photos ou son
                // poster, sans zone noire.
                quoted.video = None;
            }
        }
    }
    let card = tweet_card::render_tweet_card_with_slots(&content)?;
    let text_chars = Some(tweet_card::card_text_chars(&content));
    let has_parent = card
        .video_slots
        .iter()
        .any(|slot| slot.target == CardVideoTarget::Parent);
    let has_quoted = card
        .video_slots
        .iter()
        .any(|slot| slot.target == CardVideoTarget::Quoted);
    if !has_parent && !has_quoted {
        return write_tweet_card_png(temp_dir, &card.png, canonical_url, text_chars);
    }
    match tweet_card_video::compose_tweet_card_video(
        config,
        temp_dir,
        &card,
        parent_video.map(|video| video.path.as_path()),
        quoted_video.as_deref(),
    )
    .await
    {
        Ok(path) => {
            let size_bytes = MediaStorage::file_size(&path)?;
            Ok(DownloadResult {
                path,
                kind: Some(MediaKind::Video),
                mime: Some("video/mp4".to_string()),
                size_bytes,
                source_url: canonical_url.to_string(),
                title: None,
                text_chars,
            })
        }
        // Seule la vidéo citée manquait : la carte PNG reste valable.
        Err(error) if !has_parent => {
            tracing::debug!("composition de la vidéo citée impossible : {error}");
            if let Some(quoted) = content.quoted.as_mut() {
                quoted.video = None;
            }
            let card = tweet_card::render_tweet_card_with_slots(&content)?;
            write_tweet_card_png(temp_dir, &card.png, canonical_url, text_chars)
        }
        Err(error) => Err(error),
    }
}

/// Écrit la carte PNG et renvoie le téléchargement prêt à normaliser.
fn write_tweet_card_png(
    temp_dir: &Path,
    png: &[u8],
    canonical_url: &str,
    text_chars: Option<usize>,
) -> MediaResult<DownloadResult> {
    let path = temp_dir.join("tweet-card.png");
    fs::write(&path, png).map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "écriture de la carte tweet",
            &error,
        )
    })?;
    Ok(DownloadResult {
        path,
        kind: Some(MediaKind::Image),
        mime: Some("image/png".to_string()),
        size_bytes: png.len() as u64,
        source_url: canonical_url.to_string(),
        title: None,
        text_chars,
    })
}

/// Télécharge l'avatar de l'auteur et le convertit en PNG 192×192.
///
/// Twitter sert des JPEG (aucun décodeur JPEG n'est embarqué) : ffmpeg fait la
/// conversion. Toute erreur rend `None` (cercle avec l'initiale) et n'échoue
/// jamais le téléchargement.
async fn download_tweet_avatar(
    config: &MediaConfig,
    value: &serde_json::Value,
    temp_dir: &Path,
) -> Option<Vec<u8>> {
    let url = twitter::extract_avatar_url(value)?;
    let input = match download_http(config, &url, temp_dir, &[]).await {
        Ok(download) => download.path,
        Err(error) => {
            tracing::debug!(%url, "avatar du tweet indisponible : {error}");
            return None;
        }
    };
    let output = temp_dir.join("tweet-avatar.png");
    let args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-i".to_string(),
        input.display().to_string(),
        "-vf".to_string(),
        "scale=192:192".to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        output.display().to_string(),
    ];
    if let Err(error) = process::run_command(
        &config.tools.ffmpeg,
        &args,
        config.download.timeout,
        MediaErrorCode::TranscodeFailed,
    )
    .await
    {
        tracing::debug!("conversion de l'avatar du tweet impossible : {error}");
        return None;
    }
    match fs::read(&output) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::debug!("lecture de l'avatar du tweet impossible : {error}");
            None
        }
    }
}

/// Filtre ffmpeg de conversion des images de carte : au plus 1800 px par côté,
/// jamais agrandies.
///
/// `scale=1800:1800:force_original_aspect_ratio=decrease` agrandissait les
/// images plus petites que la boîte (une photo 1234×1326 devenait 1675×1800),
/// soit plusieurs mégaoctets de PNG pour une carte qui l'affiche sur 984 px de
/// large. Les bornes `min(iw,1800)`/`min(ih,1800)` laissent ffmpeg réduire les
/// grandes images et garder les petites à leur taille d'origine.
const CARD_IMAGE_SCALE_FILTER: &str =
    "scale=w='min(iw,1800)':h='min(ih,1800)':force_original_aspect_ratio=decrease";

/// Construit les arguments ffmpeg de conversion d'une image de carte en PNG
/// (fonction pure, testable).
fn card_image_png_args(input: &Path, output: &Path) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-i".to_string(),
        input.display().to_string(),
        "-vf".to_string(),
        CARD_IMAGE_SCALE_FILTER.to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        output.display().to_string(),
    ]
}

/// Télécharge une image et la convertit en PNG pour une carte.
///
/// Aucun décodeur JPEG/WEBP n'est embarqué : ffmpeg fait la conversion, borne
/// l'image à 1800 px par côté et ne l'agrandit jamais. Toute erreur rend
/// `None` (image absente de la carte) et n'échoue jamais le téléchargement.
pub(crate) async fn download_card_image_png(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    name: &str,
    headers: &[(&str, &str)],
) -> Option<Vec<u8>> {
    let input = match download_http(config, url, temp_dir, headers).await {
        Ok(download) => download.path,
        Err(error) => {
            tracing::debug!(%url, "image de carte indisponible : {error}");
            return None;
        }
    };
    let output = temp_dir.join(format!("{name}.png"));
    let args = card_image_png_args(&input, &output);
    if let Err(error) = process::run_command(
        &config.tools.ffmpeg,
        &args,
        config.download.timeout,
        MediaErrorCode::TranscodeFailed,
    )
    .await
    {
        tracing::debug!("conversion de l'image de carte impossible : {error}");
        return None;
    }
    match fs::read(&output) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            tracing::debug!("lecture de l'image de carte impossible : {error}");
            None
        }
    }
}

/// Télécharge une photo de tweet et la convertit en PNG pour la carte.
///
/// L'originale (`name=orig`) est demandée d'abord ; à défaut, l'URL telle
/// quelle. ffmpeg borne l'image à 1800 px par côté sans jamais l'agrandir
/// (aucun décodeur JPEG n'est embarqué). Toute erreur rend `None` (photo
/// absente de la carte) et n'échoue jamais le téléchargement.
async fn download_tweet_photo_png(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    name: &str,
) -> Option<Vec<u8>> {
    let original = twitter::photo_original_url(url);
    if original != url {
        if let Some(png) = download_card_image_png(config, &original, temp_dir, name, &[]).await {
            return Some(png);
        }
    }
    download_card_image_png(config, url, temp_dir, name, &[]).await
}

/// Télécharge la vidéo du tweet cité, jouée dans le bloc de citation.
async fn download_tweet_quoted_video(
    value: &serde_json::Value,
    config: &MediaConfig,
    temp_dir: &Path,
) -> Option<PathBuf> {
    let variants = twitter::quoted_tweet_video_variants(value);
    let best = twitter::pick_variant(&variants)?;
    match download_http(config, &best.url, temp_dir, &[]).await {
        Ok(download) => Some(download.path),
        Err(error) => {
            tracing::debug!(
                url = %best.url,
                "téléchargement de la vidéo du tweet cité échoué : {error}"
            );
            None
        }
    }
}

/// Assemble des images en vidéo de carrousel et renvoie le téléchargement prêt.
async fn build_carousel_download(
    config: &MediaConfig,
    temp_dir: &Path,
    images: &[PathBuf],
    audio: Option<&Path>,
    is_vertical: bool,
    source_url: String,
    title: Option<String>,
) -> MediaResult<DownloadResult> {
    let output = temp_dir.join("carousel.mp4");
    let dimensions = transcode::carousel_dimensions(config.video.max_height, is_vertical);
    transcode::build_carousel_video(
        &config.tools.ffmpeg,
        images,
        audio,
        &output,
        dimensions,
        config,
    )
    .await?;
    let size_bytes = MediaStorage::file_size(&output)?;
    Ok(DownloadResult {
        path: output,
        kind: Some(MediaKind::Video),
        mime: Some("video/mp4".to_string()),
        size_bytes,
        source_url,
        title,
        text_chars: None,
    })
}

/// Télécharge via `yt-dlp` avec les replis YouTube.
pub async fn download_youtube(
    config: &MediaConfig,
    canonical_url: &str,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    let first =
        download_with_ytdlp(config, canonical_url, temp_dir, &YtdlpOptions::default()).await;
    let first_error = match first {
        Ok(download) => return Ok(download),
        Err(error) => error,
    };
    let lowered = first_error
        .raw_message()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let auth_related = first_error.is(MediaErrorCode::PrivateOrAuthRequired)
        || lowered.contains("sign in")
        || lowered.contains("bot")
        || lowered.contains("login");
    if auth_related {
        let android = YtdlpOptions {
            youtube_player_client: Some("android".to_string()),
            ..YtdlpOptions::default()
        };
        match download_with_ytdlp(config, canonical_url, temp_dir, &android).await {
            Ok(download) => return Ok(download),
            Err(error) => tracing::debug!("repli YouTube android échoué : {error}"),
        }
        // Dernier repli d'authentification : le cookie YouTube configuré.
        // Il n'est jamais envoyé pour une vidéo publique, seulement après un
        // échec classé « connexion requise ».
        if config.tools.youtube_cookie.is_some() {
            let with_cookie = YtdlpOptions {
                use_youtube_cookie: true,
                ..YtdlpOptions::default()
            };
            match download_with_ytdlp(config, canonical_url, temp_dir, &with_cookie).await {
                Ok(download) => return Ok(download),
                Err(error) => tracing::debug!("repli YouTube cookie échoué : {error}"),
            }
        }
    }
    let format_error = first_error.is(MediaErrorCode::DownloadFailed)
        || lowered.contains("requested format")
        || lowered.contains("format is not available");
    if format_error {
        let relaxed = YtdlpOptions {
            format_override: Some(YOUTUBE_RELAXED_YTDLP_FORMAT.to_string()),
            merge: false,
            ..YtdlpOptions::default()
        };
        match download_with_ytdlp(config, canonical_url, temp_dir, &relaxed).await {
            Ok(download) => return Ok(download),
            Err(error) => return Err(first_error.most_relevant(error)),
        }
    }
    Err(first_error)
}

/// Construit les arguments `yt-dlp` partagés par le téléchargement vers un
/// fichier et la lecture progressive vers la sortie standard.
///
/// L'ordre est stable : options générales, filtre de direct, borne de taille,
/// format, puis les options conditionnelles (fragments, client YouTube).
pub(crate) fn ytdlp_common_args(
    config: &MediaConfig,
    format: &str,
    options: &YtdlpOptions,
) -> Vec<String> {
    let max_megabytes = config.download.max_size_bytes / BYTES_PER_MB;
    let mut args = vec![
        "--no-playlist".to_string(),
        "--no-progress".to_string(),
        "--no-warnings".to_string(),
        // A live would be recorded until the timeout: yt-dlp skips it and the
        // caller relays it instead (see `crate::live`).
        "--match-filter".to_string(),
        crate::live::LIVE_MATCH_FILTER.to_string(),
        "--max-filesize".to_string(),
        format!("{max_megabytes}M"),
        "--format".to_string(),
        format.to_string(),
    ];
    if config.tools.ytdlp_concurrent_fragments > 1 {
        args.push("--concurrent-fragments".to_string());
        args.push(config.tools.ytdlp_concurrent_fragments.to_string());
    }
    if let Some(client_name) = &options.youtube_player_client {
        args.push("--extractor-args".to_string());
        args.push(format!("youtube:player_client={client_name}"));
    }
    args
}

/// What the merge of a picture and a sound in two files asks of ffmpeg: both
/// keep their dates (`-copyts`), all moved together so that the first is at
/// zero. Left to ffmpeg, each file would count from its own start, and a sound
/// that starts after its picture in its file would come out with it.
const MERGE_KEEPS_DATES: [&str; 4] = [
    "--postprocessor-args",
    "Merger+ffmpeg_i1:-copyts",
    "--postprocessor-args",
    "Merger+ffmpeg_o:-avoid_negative_ts make_zero",
];

/// Construit les arguments `yt-dlp` (hors cookies et sortie).
pub fn build_ytdlp_args(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    options: &YtdlpOptions,
) -> Vec<String> {
    let format = options
        .format_override
        .clone()
        .unwrap_or_else(|| config.tools.ytdlp_format.clone());
    let mut args = ytdlp_common_args(config, &format, options);
    // Le titre est imprimé AVANT le chemin : le parseur du chemin lit la
    // sortie en partant de la fin, la ligne de chemin reste donc la
    // dernière candidate, et le titre est ce qui précède.
    // Says whether the source is live before the match filter below skips
    // it (see `crate::live::LIVE_STATUS_PRINT`).
    let prints = [
        "--print".to_string(),
        crate::live::LIVE_STATUS_PRINT.to_string(),
        "--print".to_string(),
        "after_move:%(title)s".to_string(),
        "--print".to_string(),
        "after_move:filepath".to_string(),
    ];
    // The three `--print` pairs keep their place after the general options.
    args.splice(3..3, prints);
    if options.merge {
        args.push("--merge-output-format".to_string());
        args.push("mp4".to_string());
        args.extend(MERGE_KEEPS_DATES.map(String::from));
    }
    args.push("-o".to_string());
    args.push(temp_dir.join("download.%(ext)s").display().to_string());
    // Option terminator: guarantees the url that follows can never be read
    // as a yt-dlp option, even when it starts with a dash.
    args.push("--".to_string());
    args.push(url.to_string());
    args
}

/// Sorties `--print` analysées d'un téléchargement `yt-dlp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YtdlpOutput {
    /// Chemin du fichier téléchargé, imprimé par `yt-dlp`.
    pub path: Option<PathBuf>,
    /// Titre de la source imprimé par `yt-dlp` (`NA` ou vide → `None`).
    pub title: Option<String>,
}

/// Analyse la sortie `--print` de `yt-dlp` : le titre puis le chemin, dans cet
/// ordre (voir [`build_ytdlp_args`]).
///
/// Le chemin est reconnu en partant de la fin (dernière ligne non technique
/// qui ressemble à un chemin), donc une ligne de titre ressemblant à un chemin
/// ne peut pas le détourner ; le titre est l'ensemble des lignes non techniques
/// qui précèdent la ligne de chemin — un titre contenant des retours à la
/// ligne est réassemblé.
pub fn parse_ytdlp_output(stdout: &str, temp_dir: &Path) -> YtdlpOutput {
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    let mut path = None;
    let mut title = None;
    for (index, line) in lines.iter().enumerate().rev() {
        if is_ytdlp_junk_line(line) {
            continue;
        }
        if let Some(recognized) = ytdlp_path_from_line(line, temp_dir) {
            path = Some(recognized);
            title = ytdlp_title_from_lines(&lines[..index]);
            break;
        }
    }
    YtdlpOutput { path, title }
}

/// Parse le chemin de sortie imprimé par `yt-dlp`.
pub fn parse_ytdlp_output_path(stdout: &str, temp_dir: &Path) -> Option<PathBuf> {
    parse_ytdlp_output(stdout, temp_dir).path
}

/// Titre d'une ligne imprimée par `yt-dlp` : `NA` (champ absent) ou vide → `None`.
fn ytdlp_print_title(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "NA" {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Titre imprimé avant la ligne de chemin : lignes non techniques jointes
/// (réassemblage d'un titre multi-lignes), filtrées des valeurs vides.
fn ytdlp_title_from_lines(before: &[&str]) -> Option<String> {
    let joined = before
        .iter()
        .filter(|line| !is_ytdlp_junk_line(line))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    ytdlp_print_title(&joined)
}

/// Ligne de sortie à ignorer (vide, ou journal `yt-dlp` en `[...]`).
fn is_ytdlp_junk_line(line: &str) -> bool {
    line.is_empty() || line.starts_with('[')
}

/// Reconnaît une ligne de chemin : JSON `_filename`, sortie `download.<ext>`
/// relative au dossier temporaire, ou chemin absolu/existant.
fn ytdlp_path_from_line(trimmed: &str, temp_dir: &Path) -> Option<PathBuf> {
    if trimmed.starts_with('{') {
        let value = serde_json::from_str::<serde_json::Value>(trimmed).ok()?;
        let path = value.get("_filename").and_then(|path| path.as_str())?;
        let path = PathBuf::from(path.trim());
        if path.is_absolute() {
            return Some(path);
        }
        return Some(temp_dir.join(path));
    }
    if trimmed.starts_with("download.") {
        return Some(temp_dir.join(trimmed));
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() || path.exists() {
        return Some(path);
    }
    None
}

/// Trouve le fichier téléchargé le plus récent dans un répertoire temporaire.
pub fn find_downloaded_file(dir: &Path) -> MediaResult<Option<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture du dossier temporaire",
                &error,
            ));
        }
    };
    let mut candidates: Vec<(i64, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.ends_with(".part") || name.ends_with(".ytdl") || name.starts_with('.') {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or_default();
        candidates.push((modified, entry.path()));
    }
    candidates.sort_by_key(|(modified, _)| *modified);
    Ok(candidates.pop().map(|(_, path)| path))
}

/// Sélectionne le cookie à envoyer à `yt-dlp` et son domaine Netscape.
///
/// TikTok est le seul site dont le cookie part dès la première tentative. Le
/// cookie YouTube n'est ajouté que si l'appelant l'a demandé (`options`), donc
/// jamais pour une vidéo qui se télécharge sans authentification. Aucun cookie
/// n'est envoyé à un site tiers.
fn cookie_for_url<'a>(
    config: &'a MediaConfig,
    url: &str,
    options: &YtdlpOptions,
) -> Option<(&'a str, &'static str)> {
    if is_tiktok_url(url) {
        config
            .tools
            .tiktok_cookie
            .as_deref()
            .map(|cookie| (cookie, ".tiktok.com"))
    } else if options.use_youtube_cookie && is_youtube_url(url) {
        config
            .tools
            .youtube_cookie
            .as_deref()
            .map(|cookie| (cookie, ".youtube.com"))
    } else {
        None
    }
}

/// Ajoute `--cookies <fichier>` aux arguments quand la source a un cookie
/// configuré et autorisé pour cette tentative.
pub(crate) fn add_source_cookie_args(
    args: &mut Vec<String>,
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    options: &YtdlpOptions,
) -> MediaResult<()> {
    add_source_cookie_args_named(args, config, url, &temp_dir.join("cookies.txt"), options)
}

/// Écrit le cookie de la source à `cookie_path` puis ajoute `--cookies`.
///
/// L'acquisition progressive passe son propre chemin : plusieurs `yt-dlp`
/// concurrents ne doivent jamais partager (ni réécrire) le `cookies.txt`
/// classique.
pub(crate) fn add_source_cookie_args_named(
    args: &mut Vec<String>,
    config: &MediaConfig,
    url: &str,
    cookie_path: &Path,
    options: &YtdlpOptions,
) -> MediaResult<()> {
    let Some((cookie, domain)) = cookie_for_url(config, url, options) else {
        return Ok(());
    };
    if cookie.trim().is_empty() {
        return Ok(());
    }
    write_cookie_file_at(cookie_path, cookie, domain)?;
    if let Some(index) = args.iter().position(|argument| argument == "-o") {
        args.insert(index, cookie_path.display().to_string());
        args.insert(index, "--cookies".to_string());
    }
    Ok(())
}

/// Télécharge via `yt-dlp` (cookies de la source inclus si configurés).
pub async fn download_with_ytdlp(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    options: &YtdlpOptions,
) -> MediaResult<DownloadResult> {
    let mut args = build_ytdlp_args(config, url, temp_dir, options);
    add_source_cookie_args(&mut args, config, url, temp_dir, options)?;
    let output = crate::process::run_command(
        &config.tools.ytdlp,
        &args,
        config.download.timeout,
        MediaErrorCode::DownloadFailed,
    )
    .await?;
    if crate::live::ytdlp_skipped_live(&output.stdout) {
        return Err(MediaError::new(
            MediaErrorCode::LiveStream,
            "ce lien pointe sur un direct en cours",
        ));
    }
    let parsed = parse_ytdlp_output(&output.stdout, temp_dir);
    let path = match parsed.path {
        Some(path) if path.exists() => path,
        _ => find_downloaded_file(temp_dir)?.ok_or_else(|| {
            MediaError::new(
                MediaErrorCode::DownloadFailed,
                "yt-dlp n'a produit aucun fichier téléchargé",
            )
        })?,
    };
    let size_bytes = MediaStorage::file_size(&path)?;
    if size_bytes > config.download.max_size_bytes {
        let _removed = fs::remove_file(&path);
        return Err(MediaError::new(
            MediaErrorCode::FileTooLarge,
            "le média téléchargé dépasse la taille maximale",
        ));
    }
    let bytes = read_header_bytes(&path, 32);
    let kind = sniff_kind(&bytes).or_else(|| kind_from_url(&path.display().to_string()));
    let mime = path
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(mime_from_extension)
        .map(str::to_string)
        .or_else(|| kind.map(|kind| default_mime(kind).to_string()));
    Ok(DownloadResult {
        path,
        kind,
        mime,
        size_bytes,
        source_url: url.to_string(),
        title: parsed.title,
        text_chars: None,
    })
}

/// Réponse d'une URL directe : un média enregistré, ou la page HTML qui le
/// décrit.
enum DirectResponse {
    Media(DownloadResult),
    Html { body: String, status: u16 },
}

/// Télécharge une URL directe en streaming, avec plafond de taille.
pub async fn download_http(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    headers: &[(&str, &str)],
) -> MediaResult<DownloadResult> {
    match download_http_response(config, url, temp_dir, headers).await? {
        DirectResponse::Media(download) => Ok(download),
        DirectResponse::Html { status, .. } => Err(html_page_error(status)),
    }
}

/// Requête directe : un non-HTML est enregistré comme média, un HTML est lu
/// comme page (borné) pour que l'appelant en extraie les balises Open Graph.
async fn download_http_response(
    config: &MediaConfig,
    url: &str,
    temp_dir: &Path,
    headers: &[(&str, &str)],
) -> MediaResult<DirectResponse> {
    let (response, final_url) = http::send_guarded(
        &config.download,
        reqwest::Method::GET,
        url,
        config.download.timeout,
        headers,
    )
    .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(http::request_error_for_status(status.as_u16(), url));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if is_html_content_type(content_type.as_deref()) {
        let body = http::read_text(response).await?;
        return Ok(DirectResponse::Html {
            body,
            status: status.as_u16(),
        });
    }
    let extension = content_type
        .as_deref()
        .and_then(extension_from_mime)
        .unwrap_or("bin");
    let sequence = DOWNLOAD_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let path = temp_dir.join(format!("download-{sequence}.{extension}"));
    if let Some(parent) = path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "création du dossier temporaire",
                &error,
            ));
        }
    }

    // Découpage en segments quand le serveur annonce des plages : les
    // connexions parallèles réduisent d'autant le temps passé à attendre le
    // dernier octet du fichier. Un serveur qui ignore `Range`, annonce une
    // taille incohérente ou dépasse le plafond fait simplement retomber sur le
    // flux séquentiel, qui applique le plafond octet par octet, sans seconde
    // requête : la réponse initiale n'a pas encore été lue.
    let ranged = ranged_plan_for_response(
        response.headers(),
        config.download.parallel_connections,
        config.download.max_size_bytes,
    );
    let mut total: u64 = 0;
    let mut header = Vec::new();
    if let Some((content_length, plan)) = ranged {
        let segments = plan.len();
        match download_ranges(config, &final_url, headers, &path, &plan, content_length).await {
            Ok((ranged_total, sniffed)) => {
                total = ranged_total;
                header = sniffed;
            }
            Err(error) if error.is(MediaErrorCode::FileTooLarge) => {
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    segments,
                    "téléchargement : segments parallèles abandonnés, repli séquentiel"
                );
            }
        }
    }

    if total == 0 {
        let mut response = response;
        let mut file = match tokio::fs::File::create(&path).await {
            Ok(file) => file,
            Err(error) => {
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "création du fichier temporaire",
                    &error,
                ));
            }
        };
        let streaming = async {
            while let Some(chunk) = response.chunk().await.map_err(http::request_error)? {
                total = total.saturating_add(chunk.len() as u64);
                if total > config.download.max_size_bytes {
                    return Err(MediaError::new(
                        MediaErrorCode::FileTooLarge,
                        "le média dépasse la taille maximale autorisée",
                    ));
                }
                if header.len() < 32 {
                    let take = chunk.len().min(32 - header.len());
                    header.extend_from_slice(&chunk[..take]);
                }
                file.write_all(&chunk).await.map_err(|error| {
                    MediaError::from_io(
                        MediaErrorCode::DownloadFailed,
                        "écriture du fichier téléchargé",
                        &error,
                    )
                })?;
            }
            file.flush().await.map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "finalisation du fichier téléchargé",
                    &error,
                )
            })?;
            Ok::<(), MediaError>(())
        }
        .await;
        if let Err(error) = streaming {
            let _removed = fs::remove_file(&path);
            return Err(error);
        }
        if total == 0 {
            let _removed = fs::remove_file(&path);
            return Err(MediaError::new(
                MediaErrorCode::InvalidMedia,
                "le téléchargement n'a produit aucun octet",
            ));
        }
    }
    let kind = content_type
        .as_deref()
        .and_then(kind_from_mime)
        .or_else(|| sniff_kind(&header))
        .or_else(|| kind_from_url(url));
    let mime = content_type
        .clone()
        .or_else(|| kind.map(|kind| default_mime(kind).to_string()));
    Ok(DirectResponse::Media(DownloadResult {
        path,
        kind,
        mime,
        size_bytes: total,
        source_url: final_url.to_string(),
        title: None,
        text_chars: None,
    }))
}

/// Taille minimale d'un média pour tenter un découpage en segments.
const RANGE_MIN_BYTES: u64 = 4 * BYTES_PER_MB;
/// Taille minimale d'un segment `Range` : en dessous, la latence d'une
/// connexion supplémentaire coûte plus que le temps gagné.
const MIN_RANGE_SEGMENT_BYTES: u64 = BYTES_PER_MB;

/// Plan de découpage pour une réponse `Accept-Ranges: bytes`, ou `None` quand
/// le flux séquentiel reste le bon choix : plages non annoncées, une seule
/// connexion, taille inconnue, ou taille annoncée au-delà du plafond (le flux
/// séquentiel applique alors le plafond octet par octet).
fn ranged_plan_for_response(
    headers: &reqwest::header::HeaderMap,
    max_connections: usize,
    max_size_bytes: u64,
) -> Option<(u64, Vec<(u64, u64)>)> {
    if !accept_ranges_bytes(headers) {
        return None;
    }
    let content_length = declared_content_length(headers)?;
    if content_length > max_size_bytes {
        return None;
    }
    ranged_download_plan(content_length, max_connections).map(|plan| (content_length, plan))
}

/// Plan de téléchargement parallèle pour une taille annoncée, ou `None` quand
/// le flux séquentiel reste le bon choix (petit fichier, une seule connexion).
///
/// Les segments sont contigus et couvrent exactement `total_bytes` : le
/// dernier octet du dernier segment est `total_bytes - 1`.
fn ranged_download_plan(total_bytes: u64, max_connections: usize) -> Option<Vec<(u64, u64)>> {
    if max_connections < 2 || total_bytes < RANGE_MIN_BYTES {
        return None;
    }
    let max = u64::try_from(max_connections).unwrap_or(u64::MAX);
    let count = (total_bytes / MIN_RANGE_SEGMENT_BYTES).clamp(2, max);
    Some(plan_range_segments(total_bytes, count))
}

/// Découpe `total_bytes` en `count` plages inclusives `(début, fin)`.
fn plan_range_segments(total_bytes: u64, count: u64) -> Vec<(u64, u64)> {
    (0..count)
        .map(|index| {
            let start = total_bytes * index / count;
            let end = total_bytes * (index + 1) / count;
            (start, end.saturating_sub(1))
        })
        .collect()
}

/// Un serveur sait servir des plages d'octets s'il annonce `Accept-Ranges:
/// bytes` sur la réponse initiale.
fn accept_ranges_bytes(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("bytes"))
}

/// Taille totale annoncée par `Content-Length`.
fn declared_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Chemin du fichier partiel du segment `index`.
fn part_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".part-{index}"));
    PathBuf::from(name)
}

/// Télécharge les segments en parallèle puis concatène les partiels dans
/// `path`. Renvoie la taille écrite et les premiers octets du fichier (pour
/// reconnaître le format quand le serveur n'annonce pas de type MIME).
async fn download_ranges(
    config: &MediaConfig,
    final_url: &reqwest::Url,
    headers: &[(&str, &str)],
    path: &Path,
    ranges: &[(u64, u64)],
    expected_total: u64,
) -> MediaResult<(u64, Vec<u8>)> {
    let url = final_url.to_string();
    // Un en-tête `Range` fourni par l'appelant fausserait chaque segment : les
    // tâches ci-dessous posent le leur.
    let owned_headers: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("range"))
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    let parts: Vec<PathBuf> = (0..ranges.len())
        .map(|index| part_path(path, index))
        .collect();
    let mut set = tokio::task::JoinSet::new();
    for (index, (start, end)) in ranges.iter().copied().enumerate() {
        let config = config.clone();
        let url = url.clone();
        let segment_headers = owned_headers.clone();
        let part = parts[index].clone();
        set.spawn(async move {
            download_range(&config, &url, &segment_headers, &part, start, end).await
        });
    }
    let mut failure: Option<MediaError> = None;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                failure = Some(error);
                set.abort_all();
                break;
            }
            Err(error) => {
                failure = Some(MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("tâche de segment interrompue : {error}"),
                ));
                set.abort_all();
                break;
            }
        }
    }
    // Les tâches avortées doivent avoir rendu la main avant qu'on supprime
    // leurs partiels, sinon elles peuvent recréer le fichier après coup.
    while set.join_next().await.is_some() {}
    if let Some(error) = failure {
        remove_parts(&parts);
        return Err(error);
    }
    let concatenated = concatenate_parts(&parts, path, expected_total).await;
    remove_parts(&parts);
    let (total, sniffed) = match concatenated {
        Ok(concatenated) => concatenated,
        Err(error) => {
            let _removed = fs::remove_file(path);
            return Err(error);
        }
    };
    if total > config.download.max_size_bytes {
        let _removed = fs::remove_file(path);
        return Err(MediaError::new(
            MediaErrorCode::FileTooLarge,
            "le média dépasse la taille maximale autorisée",
        ));
    }
    // Ce que protège ce log : un téléchargement découpé doit être distinguable
    // d'un flux séquentiel, sinon une régression du découpage passe inaperçue.
    tracing::info!(
        segments = ranges.len(),
        bytes = total,
        "téléchargement : segments parallèles"
    );
    Ok((total, sniffed))
}

/// Télécharge une plage `Range` dans un fichier partiel et vérifie qu'elle est
/// complète.
async fn download_range(
    config: &MediaConfig,
    url: &str,
    headers: &[(String, String)],
    part: &Path,
    start: u64,
    end: u64,
) -> MediaResult<()> {
    let mut range_headers = headers.to_vec();
    range_headers.push(("range".to_string(), format!("bytes={start}-{end}")));
    let (response, _final_url) = http::send_guarded_headers(
        &config.download,
        reqwest::Method::GET,
        url,
        config.download.timeout,
        &range_headers,
    )
    .await?;
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            format!(
                "le serveur n'a pas honoré la plage demandée (HTTP {})",
                response.status().as_u16()
            ),
        ));
    }
    let expected = end.saturating_sub(start).saturating_add(1);
    let mut file = tokio::fs::File::create(part).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "création du fichier temporaire",
            &error,
        )
    })?;
    let mut written: u64 = 0;
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(http::request_error)? {
        written = written.saturating_add(chunk.len() as u64);
        if written > expected {
            return Err(MediaError::new(
                MediaErrorCode::DownloadFailed,
                "le segment dépasse la plage demandée",
            ));
        }
        file.write_all(&chunk).await.map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "écriture du fichier téléchargé",
                &error,
            )
        })?;
    }
    file.flush().await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "finalisation du fichier téléchargé",
            &error,
        )
    })?;
    if written != expected {
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            "segment de téléchargement incomplet",
        ));
    }
    Ok(())
}

/// Concatène les partiels dans `path` (ordre des segments) et vérifie la
/// taille totale annoncée.
async fn concatenate_parts(
    parts: &[PathBuf],
    path: &Path,
    expected_total: u64,
) -> MediaResult<(u64, Vec<u8>)> {
    let mut out = tokio::fs::File::create(path).await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "création du fichier téléchargé",
            &error,
        )
    })?;
    let mut total: u64 = 0;
    let mut sniffed = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    for part in parts {
        let mut input = tokio::fs::File::open(part).await.map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture du segment téléchargé",
                &error,
            )
        })?;
        loop {
            let read = input.read(&mut buffer).await.map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "lecture du segment téléchargé",
                    &error,
                )
            })?;
            if read == 0 {
                break;
            }
            if sniffed.len() < 32 {
                let take = read.min(32 - sniffed.len());
                sniffed.extend_from_slice(&buffer[..take]);
            }
            out.write_all(&buffer[..read]).await.map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "écriture du fichier téléchargé",
                    &error,
                )
            })?;
            total = total.saturating_add(read as u64);
        }
    }
    out.flush().await.map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "finalisation du fichier téléchargé",
            &error,
        )
    })?;
    if total != expected_total {
        let _removed = fs::remove_file(path);
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            format!("taille téléchargée incohérente : {total} octets au lieu de {expected_total}"),
        ));
    }
    Ok((total, sniffed))
}

/// Supprime les partiels d'un découpage (meilleur effort).
fn remove_parts(parts: &[PathBuf]) {
    for part in parts {
        let _removed = fs::remove_file(part);
    }
}

/// Une page est du HTML si son type l'annonce ; `application/xhtml+xml` est du
/// HTML servi sous un autre nom MIME.
fn is_html_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|content_type| {
        let content_type = content_type.to_ascii_lowercase();
        content_type.contains("text/html") || content_type.contains("application/xhtml+xml")
    })
}

fn html_page_error(status: u16) -> MediaError {
    MediaError::new(
        MediaErrorCode::DownloadFailed,
        format!("la source a renvoyé une page HTML au lieu d'un média (HTTP {status})"),
    )
}

/// Télécharge une publication TikTok (vidéo, image ou carrousel assemblé).
///
/// Les URL signées du CDN exigent les cookies de session de la page et un
/// Referer, et le CDN répond parfois 403 à un candidat valide : chaque
/// candidat est essayé, puis `yt-dlp` sert de repli pour les vidéos.
pub async fn download_tiktok(
    source: &MediaSource,
    config: &MediaConfig,
    temp_dir: &Path,
) -> MediaResult<DownloadResult> {
    if let Some(comment_id) = tiktok_comment_id(&source.canonical_url) {
        match tiktok_comment::download_tiktok_comment(source, &comment_id, config, temp_dir).await {
            Ok(download) => return Ok(download),
            Err(error) => tracing::warn!(
                %comment_id,
                "carte du commentaire TikTok indisponible, repli sur la vidéo : {error}"
            ),
        }
    }
    download_tiktok_media(source, config, temp_dir, false).await
}

/// Télécharge le média d'une page TikTok (vidéo, yt-dlp ou carrousel).
///
/// `prefer_video` force un carrousel photo en vidéo (diaporama), pour pouvoir
/// l'incruster dans une carte de commentaire. Pour une publication `/video/`
/// ou `/photo/`, un résultat audio seul est refusé : l'ingestion échoue au
/// lieu de publier la musique à la place du contenu visuel.
pub(crate) async fn download_tiktok_media(
    source: &MediaSource,
    config: &MediaConfig,
    temp_dir: &Path,
    prefer_video: bool,
) -> MediaResult<DownloadResult> {
    let page = tiktok::fetch_tiktok_page(config, &source.canonical_url).await?;
    let expects_visual = tiktok_post_kind(&source.canonical_url).is_some();
    let music = is_tiktok_music_url(&source.canonical_url);
    let mut last_error: Option<MediaError> = None;
    for candidate in &page.video_candidates {
        let owned_headers = tiktok::media_headers(config, &page, candidate);
        let headers = tiktok::header_pairs(&owned_headers);
        match download_http(config, &candidate.url, temp_dir, &headers).await {
            Ok(download) => match ensure_tiktok_visual_media(source, download) {
                Ok(download) => return Ok(download),
                Err(error) => {
                    last_error = Some(match last_error {
                        Some(previous) => previous.most_relevant(error),
                        None => error,
                    });
                }
            },
            Err(error) => {
                if error.is(MediaErrorCode::FileTooLarge) {
                    return Err(error);
                }
                last_error = Some(match last_error {
                    Some(previous) => previous.most_relevant(error),
                    None => error,
                });
            }
        }
    }
    if music && !expects_visual {
        // Page musique : le média demandé est la piste audio elle-même, pas
        // une vidéo. On la télécharge directement quand la page l'expose,
        // avant de retomber sur `yt-dlp` (qui ne sait pas toujours résoudre
        // les pages `/music/`).
        for candidate in &page.audio_candidates {
            let owned_headers = tiktok::media_headers(config, &page, candidate);
            let headers = tiktok::header_pairs(&owned_headers);
            match download_http(config, &candidate.url, temp_dir, &headers).await {
                Ok(download) => return Ok(download),
                Err(error) => {
                    if error.is(MediaErrorCode::FileTooLarge) {
                        return Err(error);
                    }
                    last_error = Some(match last_error {
                        Some(previous) => previous.most_relevant(error),
                        None => error,
                    });
                }
            }
        }
    }
    if !page.photo_slides.is_empty() {
        match download_tiktok_carousel(&page, config, temp_dir, prefer_video).await {
            Ok(download) => match ensure_tiktok_visual_media(source, download) {
                Ok(download) => return Ok(download),
                Err(error) => {
                    last_error = Some(match last_error {
                        Some(previous) => previous.most_relevant(error),
                        None => error,
                    });
                }
            },
            Err(error) => {
                last_error = Some(match last_error {
                    Some(previous) => previous.most_relevant(error),
                    None => error,
                });
            }
        }
    } else {
        let options = tiktok_ytdlp_options(expects_visual);
        match download_with_ytdlp(config, &source.canonical_url, temp_dir, &options).await {
            Ok(download) => match ensure_tiktok_visual_media(source, download) {
                Ok(download) => return Ok(download),
                Err(error) => {
                    last_error = Some(match last_error {
                        Some(previous) => previous.most_relevant(error),
                        None => error,
                    });
                }
            },
            Err(error) => {
                tracing::debug!("repli yt-dlp TikTok échoué : {error}");
                last_error = Some(match last_error {
                    Some(previous) => previous.most_relevant(error),
                    None => error,
                });
            }
        }
    }
    if page.auth_required {
        return Err(MediaError::new(
            MediaErrorCode::PrivateOrAuthRequired,
            "contenu TikTok privé ou nécessitant une connexion",
        ));
    }
    if expects_visual && (page.is_empty() || page.has_only_audio()) {
        tracing::warn!(
            url = %source.canonical_url,
            video_candidates = page.video_candidates.len(),
            photo_slides = page.photo_slides.len(),
            audio_candidates = page.audio_candidates.len(),
            has_cookie = config
                .tools
                .tiktok_cookie
                .as_deref()
                .is_some_and(|cookie| !cookie.trim().is_empty()),
            "publication TikTok visuelle sans flux vidéo/photo"
        );
        return Err(MediaError::new(
            MediaErrorCode::PrivateOrAuthRequired,
            "TikTok n'a exposé aucun flux vidéo/photo pour une publication visuelle ; le téléchargement audio seul est refusé",
        ));
    }
    Err(classify_public_tiktok_failure(last_error.unwrap_or_else(
        || {
            MediaError::new(
                MediaErrorCode::DownloadFailed,
                "aucun média TikTok téléchargeable",
            )
        },
    )))
}

/// Options `yt-dlp` pour une publication TikTok.
///
/// Une publication vidéo/photo reçoit un sélecteur qui exige une piste vidéo :
/// sans elle, `yt-dlp` échoue au lieu de télécharger la musique seule.
fn tiktok_ytdlp_options(expects_visual: bool) -> YtdlpOptions {
    YtdlpOptions {
        format_override: expects_visual.then(|| TIKTOK_VISUAL_YTDLP_FORMAT.to_string()),
        ..YtdlpOptions::default()
    }
}

/// Refuse un téléchargement audio seul pour une publication TikTok visuelle.
///
/// Le fichier est supprimé pour ne pas laisser de piste musique dans le
/// répertoire temporaire ; l'ingestion échoue explicitement au lieu de
/// publier un média que l'utilisateur n'a pas demandé.
fn ensure_tiktok_visual_media(
    source: &MediaSource,
    download: DownloadResult,
) -> MediaResult<DownloadResult> {
    if !is_audio_only_download(&download) || is_tiktok_music_url(&source.canonical_url) {
        return Ok(download);
    }
    if let Err(error) = fs::remove_file(&download.path) {
        tracing::debug!("suppression du fichier TikTok audio-only impossible : {error}");
    }
    let message = if tiktok_post_kind(&source.canonical_url).is_some() {
        "TikTok n'a fourni qu'une piste audio pour une publication vidéo/photo ; le flux visuel nécessite une session valide"
    } else {
        "TikTok n'a fourni qu'une piste audio hors page musique ; seules les pages musique sont acceptées en audio seul"
    };
    Err(MediaError::new(
        MediaErrorCode::PrivateOrAuthRequired,
        message,
    ))
}

fn is_audio_only_download(download: &DownloadResult) -> bool {
    if download.kind == Some(MediaKind::Audio) {
        return true;
    }
    if download
        .mime
        .as_deref()
        .is_some_and(|mime| mime.trim().to_ascii_lowercase().starts_with("audio/"))
    {
        return true;
    }
    download
        .path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "mp3" | "m4a" | "aac" | "wav" | "ogg" | "opus" | "flac"
            )
        })
}

/// Reclasse l'échec d'une page publique dont le CDN a refusé l'URL signée.
///
/// Un `401`/`403` HTTP du CDN donne `PrivateOrAuthRequired` par défaut ; sur
/// une page publique ce n'est pas un contenu privé mais un téléchargement
/// refusé (cookies de session absents ou invalides). Le message conserve le
/// statut HTTP pour les journaux. Un contenu réellement privé signalé par
/// `yt-dlp` (« Private video ») n'est pas un refus HTTP et reste inchangé.
fn classify_public_tiktok_failure(error: MediaError) -> MediaError {
    let http_refusal = error.message().contains("HTTP 401") || error.message().contains("HTTP 403");
    if !error.is(MediaErrorCode::PrivateOrAuthRequired) || !http_refusal {
        return error;
    }
    MediaError::with_raw(
        MediaErrorCode::DownloadFailed,
        error.message().to_string(),
        error.raw_message().unwrap_or_default(),
    )
}

async fn download_tiktok_carousel(
    page: &tiktok::TikTokPage,
    config: &MediaConfig,
    temp_dir: &Path,
    force_video: bool,
) -> MediaResult<DownloadResult> {
    let mut images: Vec<PathBuf> = Vec::new();
    let mut last_error: Option<MediaError> = None;
    for slide in &page.photo_slides {
        if images.len() >= tiktok::MAX_CAROUSEL_IMAGES {
            break;
        }
        for candidate in slide {
            let owned_headers = tiktok::media_headers(config, page, candidate);
            let headers = tiktok::header_pairs(&owned_headers);
            match download_http(config, &candidate.url, temp_dir, &headers).await {
                Ok(download) => {
                    images.push(download.path);
                    break;
                }
                Err(error) => {
                    last_error = Some(match last_error {
                        Some(previous) => previous.most_relevant(error),
                        None => error,
                    });
                }
            }
        }
    }
    if images.is_empty() {
        return Err(last_error.unwrap_or_else(|| {
            MediaError::new(
                MediaErrorCode::DownloadFailed,
                "aucune image de carrousel TikTok téléchargeable",
            )
        }));
    }
    if images.len() == 1 && page.audio_candidates.is_empty() && !force_video {
        let path = images.remove(0);
        let size_bytes = MediaStorage::file_size(&path)?;
        let header = read_header_bytes(&path, 32);
        return Ok(DownloadResult {
            path,
            kind: sniff_kind(&header).or(Some(MediaKind::Image)),
            mime: Some("image/jpeg".to_string()),
            size_bytes,
            source_url: page
                .canonical_url
                .clone()
                .unwrap_or_else(|| "tiktok".to_string()),
            title: None,
            text_chars: None,
        });
    }
    let mut audio: Option<PathBuf> = None;
    for candidate in &page.audio_candidates {
        let owned_headers = tiktok::media_headers(config, page, candidate);
        let headers = tiktok::header_pairs(&owned_headers);
        match download_http(config, &candidate.url, temp_dir, &headers).await {
            Ok(download) => {
                audio = Some(download.path);
                break;
            }
            Err(error) => {
                tracing::debug!("piste audio TikTok indisponible : {error}");
            }
        }
    }
    build_carousel_download(
        config,
        temp_dir,
        &images,
        audio.as_deref(),
        true,
        page.canonical_url
            .clone()
            .unwrap_or_else(|| "tiktok".to_string()),
        None,
    )
    .await
}

/// Écrit un fichier de cookies Netscape pour `yt-dlp` à partir d'un en-tête
/// Cookie et du domaine de la source (`.tiktok.com`, `.youtube.com`).
pub fn write_cookie_file(
    temp_dir: &Path,
    cookie_header: &str,
    domain: &str,
) -> MediaResult<PathBuf> {
    let path = temp_dir.join("cookies.txt");
    write_cookie_file_at(&path, cookie_header, domain)?;
    Ok(path)
}

/// Écrit le jar Netscape au chemin choisi par l'appelant.
fn write_cookie_file_at(path: &Path, cookie_header: &str, domain: &str) -> MediaResult<()> {
    let mut lines = vec!["# Netscape HTTP Cookie File".to_string()];
    for (name, value) in parse_cookie_pairs(cookie_header) {
        // Un cookie vide n'a pas de valeur utile et `yt-dlp` peut le rejeter
        // avec le reste du fichier : on l'omet plutôt que d'écrire `name\t`.
        if !value.is_empty() {
            lines.push(format!(
                "{domain}\tTRUE\t/\tTRUE\t2147483647\t{name}\t{value}"
            ));
        }
    }
    lines.push(String::new());
    fs::write(path, lines.join("\n")).map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "écriture du fichier de cookies",
            &error,
        )
    })
}

/// Parse un en-tête `Cookie` en paires nom/valeur (dernier gagne).
pub fn parse_cookie_pairs(cookie_header: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for part in cookie_header.split(';') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        match pairs.iter_mut().find(|(known, _)| known == name) {
            Some(existing) => existing.1 = value.to_string(),
            None => pairs.push((name.to_string(), value.to_string())),
        }
    }
    pairs
}

/// Détecte le type de média à partir des octets d'en-tête (magic bytes).
pub fn sniff_kind(bytes: &[u8]) -> Option<MediaKind> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(MediaKind::Image);
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(MediaKind::Image);
    }
    if bytes.len() >= 4 && (&bytes[..4] == b"GIF8") {
        return Some(MediaKind::Image);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(MediaKind::Image);
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some(MediaKind::Image);
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some(MediaKind::Video);
    }
    if bytes.len() >= 4 && bytes[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some(MediaKind::Video);
    }
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return Some(MediaKind::Audio);
    }
    if bytes.len() >= 4 && &bytes[..4] == b"fLaC" {
        return Some(MediaKind::Audio);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(MediaKind::Audio);
    }
    if bytes.len() >= 3 && &bytes[..3] == b"ID3" {
        return Some(MediaKind::Audio);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        return Some(MediaKind::Audio);
    }
    None
}

/// Type MIME par défaut d'un type de média.
pub fn default_mime(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image/jpeg",
        MediaKind::Audio => "audio/mpeg",
        MediaKind::Video | MediaKind::Live => "video/mp4",
    }
}

/// Normalise la classification d'une URL en [`SourceKind`] (utilitaire).
pub fn classify(url: &str) -> SourceKind {
    classify_source(url)
}

/// `true` si l'URL est un média YouTube (utilitaire).
pub fn is_youtube(url: &str) -> bool {
    is_youtube_url(url)
}

fn read_header_bytes(path: &Path, length: usize) -> Vec<u8> {
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buffer = vec![0_u8; length];
    match file.read(&mut buffer) {
        Ok(read) => {
            buffer.truncate(read);
            buffer
        }
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn fragments_are_downloaded_together_only_when_asked() {
        for (fragments, expected) in [(0, None), (1, None), (2, Some("2"))] {
            let mut config = MediaConfig::default();
            config.tools.ytdlp_concurrent_fragments = fragments;
            let args = ytdlp_common_args(&config, "best", &YtdlpOptions::default());
            let value = args
                .iter()
                .position(|arg| arg == "--concurrent-fragments")
                .map(|index| args[index + 1].as_str());
            assert_eq!(value, expected, "{fragments}");
        }
    }

    #[test]
    fn card_image_conversion_keeps_small_images_at_their_size() {
        let args = card_image_png_args(Path::new("photo.jpg"), Path::new("photo.png"));
        let filter = args
            .windows(2)
            .find(|pair| pair[0] == "-vf")
            .map(|pair| pair[1].as_str())
            .unwrap();
        assert_eq!(filter, CARD_IMAGE_SCALE_FILTER);
        // Régression : `scale=1800:1800:force_original_aspect_ratio=decrease`
        // agrandissait les images plus petites que la boîte (1234×1326 devenait
        // 1675×1800). Les bornes doivent rester relatives à l'image source.
        assert!(filter.contains("min(iw,1800)") && filter.contains("min(ih,1800)"));
        assert!(
            !filter.contains("1800:1800"),
            "filtre agrandissant : {filter}"
        );
        assert_eq!(args.last().unwrap(), "photo.png");
    }

    #[test]
    fn builds_ytdlp_args_with_flags() {
        let config = MediaConfig::default();
        let temp_dir = Path::new("C:\\temp\\lc-media");
        let args = build_ytdlp_args(
            &config,
            "https://youtu.be/abc",
            temp_dir,
            &YtdlpOptions::default(),
        );
        assert!(args.contains(&"--no-playlist".to_string()));
        assert!(args.contains(&"--no-progress".to_string()));
        assert!(args.contains(&"--no-warnings".to_string()));
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--match-filter" && pair[1] == "!is_live"),
            "un direct ne doit jamais être enregistré : {args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair[0] == "--print"
                && pair[1] == "pre_process:[lc-media] live_status=%(live_status)s"),
            "le statut du direct est imprimé avant le filtre : {args:?}"
        );
        // Le titre est imprimé avant le chemin : la recherche du chemin part
        // de la fin, la ligne de chemin reste donc la dernière candidate.
        let title_print = args
            .windows(2)
            .position(|pair| pair[0] == "--print" && pair[1] == "after_move:%(title)s")
            .expect("print du titre");
        let path_print = args
            .windows(2)
            .position(|pair| pair[0] == "--print" && pair[1] == "after_move:filepath")
            .expect("print du chemin");
        assert!(title_print < path_print, "ordre des --print : {args:?}");
        assert!(args.contains(&"--merge-output-format".to_string()));
        // The merge keeps the dates of both files.
        let kept = [
            "--postprocessor-args",
            "Merger+ffmpeg_i1:-copyts",
            "--postprocessor-args",
            "Merger+ffmpeg_o:-avoid_negative_ts make_zero",
        ];
        assert!(args.windows(4).any(|items| items == kept), "{args:?}");
        assert!(args.contains(&"2048M".to_string()));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-o" && pair[1].contains("download.%(ext)s")));
        assert_eq!(args.last().unwrap(), "https://youtu.be/abc");
        let android = YtdlpOptions {
            youtube_player_client: Some("android".to_string()),
            merge: false,
            ..YtdlpOptions::default()
        };
        let args = build_ytdlp_args(&config, "https://youtu.be/abc", temp_dir, &android);
        assert!(args.contains(&"youtube:player_client=android".to_string()));
        assert!(!args.contains(&"--merge-output-format".to_string()));
        assert!(!args.contains(&"--postprocessor-args".to_string()));
    }

    #[test]
    fn parses_ytdlp_output_paths() {
        // Absolute on every platform: a hard-coded `C:\…` path is relative on Linux.
        let temp_dir_buf = std::env::temp_dir().join("lc-media");
        let temp_dir = temp_dir_buf.as_path();
        let absolute = temp_dir.join("download.mp4");
        assert_eq!(
            parse_ytdlp_output_path(&absolute.to_string_lossy(), temp_dir),
            Some(absolute)
        );
        assert_eq!(
            parse_ytdlp_output_path("download.mkv\n", temp_dir),
            Some(temp_dir.join("download.mkv"))
        );
        let json_path = temp_dir.join("a.mp4");
        let json_line = serde_json::json!({ "_filename": json_path.to_string_lossy() }).to_string();
        assert_eq!(
            parse_ytdlp_output_path(&json_line, temp_dir),
            Some(json_path)
        );
        assert_eq!(
            parse_ytdlp_output_path("[youtube] extraction", temp_dir),
            None
        );
        assert_eq!(parse_ytdlp_output_path("", temp_dir), None);
    }

    #[test]
    fn parses_ytdlp_titles_with_paths() {
        let temp_dir_buf = std::env::temp_dir().join("lc-media");
        let temp_dir = temp_dir_buf.as_path();
        let download = temp_dir.join("download.mp4");

        // Sortie attendue : titre puis chemin.
        let stdout = format!("Chat qui tombe\n{}\n", download.to_string_lossy());
        assert_eq!(
            parse_ytdlp_output(&stdout, temp_dir),
            YtdlpOutput {
                path: Some(download.clone()),
                title: Some("Chat qui tombe".to_string()),
            }
        );

        // Titre absent (champ inconnu de yt-dlp) : « NA ».
        let stdout = format!("NA\n{}\n", download.to_string_lossy());
        assert_eq!(
            parse_ytdlp_output(&stdout, temp_dir),
            YtdlpOutput {
                path: Some(download),
                title: None,
            }
        );

        // Journal yt-dlp seul : ni chemin ni titre.
        assert_eq!(
            parse_ytdlp_output("[youtube] abc: downloading webpage\n", temp_dir),
            YtdlpOutput {
                path: None,
                title: None,
            }
        );

        // Chemin relatif `download.<ext>` : le titre est la ligne précédente.
        let output = parse_ytdlp_output("Mon titre\n\ndownload.webm\n", temp_dir);
        assert_eq!(output.path, Some(temp_dir.join("download.webm")));
        assert_eq!(output.title.as_deref(), Some("Mon titre"));
    }

    #[test]
    fn parses_ytdlp_titles_robustly() {
        let temp_dir_buf = std::env::temp_dir().join("lc-media");
        let temp_dir = temp_dir_buf.as_path();
        let download = temp_dir.join("download.mp4");

        // Un titre multi-ligne est réassemblé.
        let stdout = format!("ligne une\nligne deux\n{}\n", download.to_string_lossy());
        assert_eq!(
            parse_ytdlp_output(&stdout, temp_dir).title.as_deref(),
            Some("ligne une\nligne deux")
        );

        // Un titre ressemblant à un chemin ne détourne pas la recherche du
        // chemin, qui part de la fin.
        let stdout = format!("download.mp4\n{}\n", download.to_string_lossy());
        let output = parse_ytdlp_output(&stdout, temp_dir);
        assert_eq!(output.path, Some(download.clone()));
        assert_eq!(output.title.as_deref(), Some("download.mp4"));

        // Empty title then path: no title.
        let stdout = format!("\n{}\n", download.to_string_lossy());
        assert_eq!(parse_ytdlp_output(&stdout, temp_dir).title, None);
    }

    #[test]
    fn finds_newest_downloaded_file() {
        let directory = tempfile::TempDir::new().unwrap();
        assert_eq!(find_downloaded_file(directory.path()).unwrap(), None);
        std::fs::write(directory.path().join("download.part"), b"x").unwrap();
        std::fs::write(directory.path().join("download.mp4"), b"video").unwrap();
        std::fs::write(directory.path().join(".cache"), b"hidden").unwrap();
        let found = find_downloaded_file(directory.path()).unwrap();
        assert_eq!(found, Some(directory.path().join("download.mp4")));
    }

    #[test]
    fn sniffs_magic_bytes() {
        assert_eq!(sniff_kind(b"\x89PNG\r\n\x1a\nrest"), Some(MediaKind::Image));
        assert_eq!(
            sniff_kind(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]),
            Some(MediaKind::Image)
        );
        assert_eq!(sniff_kind(b"GIF89a"), Some(MediaKind::Image));
        assert_eq!(
            sniff_kind(&[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p']),
            Some(MediaKind::Video)
        );
        assert_eq!(
            sniff_kind(&[0x1A, 0x45, 0xDF, 0xA3, 0x00]),
            Some(MediaKind::Video)
        );
        assert_eq!(sniff_kind(b"ID3\x04\x00"), Some(MediaKind::Audio));
        assert_eq!(sniff_kind(b"OggS...."), Some(MediaKind::Audio));
        assert_eq!(sniff_kind(b"fLaC....."), Some(MediaKind::Audio));
        assert_eq!(sniff_kind(b"RIFFxxxxWAVE"), Some(MediaKind::Audio));
        assert_eq!(
            sniff_kind(&[0xFF, 0xFB, 0x90, 0x00]),
            Some(MediaKind::Audio)
        );
        assert_eq!(sniff_kind(b"pas un media"), None);
        assert_eq!(sniff_kind(&[]), None);
    }

    #[test]
    fn cookies_are_parsed_and_written() {
        let pairs = parse_cookie_pairs("a=1; b=2; a=3; invalid; c=");
        assert_eq!(
            pairs,
            vec![
                ("a".to_string(), "3".to_string()),
                ("b".to_string(), "2".to_string()),
                ("c".to_string(), String::new())
            ]
        );
        let directory = tempfile::TempDir::new().unwrap();
        let path = write_cookie_file(
            directory.path(),
            "sessionid=abc; sid_tt=def; ttwid=",
            ".tiktok.com",
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(".tiktok.com\tTRUE\t/\tTRUE\t2147483647\tsessionid\tabc"));
        assert!(content.contains("sid_tt\tdef"));
        // Un cookie vide produisait une ligne `ttwid\t` que `yt-dlp` pouvait
        // rejeter ; le fichier doit aussi se terminer par un saut de ligne.
        assert!(!content.contains("\tttwid\t"));
        assert!(content.ends_with('\n'));
    }

    fn tiktok_source(canonical_url: &str) -> MediaSource {
        MediaSource::from_canonical(canonical_url, canonical_url)
    }

    fn fake_download(
        temp_dir: &Path,
        filename: &str,
        kind: Option<MediaKind>,
        mime: Option<&str>,
    ) -> DownloadResult {
        let path = temp_dir.join(filename);
        std::fs::write(&path, b"test").unwrap();
        DownloadResult {
            path,
            kind,
            mime: mime.map(str::to_string),
            size_bytes: 4,
            source_url: "https://www.tiktok.com/@_/video/7300000000000000003".to_string(),
            title: None,
            text_chars: None,
        }
    }

    #[test]
    fn refuses_audio_only_download_for_a_tiktok_visual_post() {
        for canonical in [
            "https://www.tiktok.com/@_/video/7300000000000000003",
            "https://www.tiktok.com/@_/photo/7300000000000000002",
        ] {
            let source = tiktok_source(canonical);
            let temp = tempfile::TempDir::new().unwrap();
            // `sniff_kind` classe un MP4 audio (`ftyp`) en Video : le MIME
            // audio doit suffire à refuser le média.
            let download = fake_download(
                temp.path(),
                "audio.m4a",
                Some(MediaKind::Video),
                Some("audio/mp4"),
            );
            let path = download.path.clone();
            let error = ensure_tiktok_visual_media(&source, download).unwrap_err();
            assert!(error.is(MediaErrorCode::PrivateOrAuthRequired), "{error}");
            assert!(!path.exists(), "le fichier audio doit être supprimé");
        }
    }

    #[test]
    fn refuses_audio_extension_without_mime_for_a_tiktok_video() {
        let source = tiktok_source("https://www.tiktok.com/@_/video/7300000000000000003");
        let temp = tempfile::TempDir::new().unwrap();
        let download = fake_download(temp.path(), "audio.m4a", None, None);
        let error = ensure_tiktok_visual_media(&source, download).unwrap_err();
        assert!(error.is(MediaErrorCode::PrivateOrAuthRequired), "{error}");
    }

    #[test]
    fn accepts_a_video_download_for_a_tiktok_video() {
        let source = tiktok_source("https://www.tiktok.com/@_/video/7300000000000000003");
        let temp = tempfile::TempDir::new().unwrap();
        let download = fake_download(
            temp.path(),
            "video.mp4",
            Some(MediaKind::Video),
            Some("video/mp4"),
        );
        assert!(ensure_tiktok_visual_media(&source, download).is_ok());
    }

    #[test]
    fn accepts_a_photo_download_for_a_tiktok_photo_post() {
        let source = tiktok_source("https://www.tiktok.com/@_/photo/7300000000000000002");
        let temp = tempfile::TempDir::new().unwrap();
        let download = fake_download(
            temp.path(),
            "photo.jpg",
            Some(MediaKind::Image),
            Some("image/jpeg"),
        );
        assert!(ensure_tiktok_visual_media(&source, download).is_ok());
    }

    #[test]
    fn refuses_audio_only_download_outside_a_tiktok_music_page() {
        let source = tiktok_source("https://www.tiktok.com/@somebody");
        let temp = tempfile::TempDir::new().unwrap();
        let download = fake_download(
            temp.path(),
            "audio.m4a",
            Some(MediaKind::Audio),
            Some("audio/mp4"),
        );
        let path = download.path.clone();
        let error = ensure_tiktok_visual_media(&source, download).unwrap_err();
        assert!(error.is(MediaErrorCode::PrivateOrAuthRequired), "{error}");
        assert!(!path.exists(), "le fichier audio doit être supprimé");
    }

    #[test]
    fn accepts_an_audio_download_for_a_tiktok_music_page() {
        let source = tiktok_source("https://www.tiktok.com/music/original-sound-1");
        let temp = tempfile::TempDir::new().unwrap();
        let download = fake_download(
            temp.path(),
            "audio.m4a",
            Some(MediaKind::Audio),
            Some("audio/mp4"),
        );
        assert!(ensure_tiktok_visual_media(&source, download).is_ok());
    }

    #[test]
    fn tiktok_visual_ytdlp_format_requires_a_video_stream() {
        let options = tiktok_ytdlp_options(true);
        let format = options.format_override.as_deref().unwrap();
        assert!(!format.contains("/best"), "sélecteur audio-only : {format}");
        for alternative in format.split('/') {
            assert!(
                alternative.contains("bv*"),
                "alternative sans piste vidéo : {alternative}"
            );
        }
        // Les alternatives filtrées sur `height<=1080` rejettent les vidéos
        // verticales 1080×1920 : le repli final doit accepter n'importe quelle
        // hauteur, mais rester une piste vidéo (`bv*`).
        assert!(
            format.ends_with("/bv*"),
            "aucun repli vidéo sans limite de hauteur : {format}"
        );
        assert!(tiktok_ytdlp_options(false).format_override.is_none());
    }

    #[test]
    fn youtube_cookie_file_uses_the_youtube_domain() {
        let directory = tempfile::TempDir::new().unwrap();
        let path =
            write_cookie_file(directory.path(), "SAPISID=abc; SID=def", ".youtube.com").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(".youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tabc"));
        assert!(content.contains("SID\tdef"));
        assert!(!content.contains(".tiktok.com"));
    }

    #[test]
    fn cookie_selection_is_site_scoped_and_youtube_is_opt_in() {
        let config = MediaConfig::from_pairs([
            ("TIKTOK_COOKIE", "sessionid=tiktok"),
            ("YOUTUBE_COOKIE", "SAPISID=youtube"),
        ]);
        let default = YtdlpOptions::default();

        assert_eq!(
            cookie_for_url(&config, "https://www.tiktok.com/@a/video/1", &default),
            Some(("sessionid=tiktok", ".tiktok.com"))
        );
        // Le cookie YouTube n'est jamais envoyé sans le drapeau de repli.
        assert_eq!(
            cookie_for_url(&config, "https://www.youtube.com/watch?v=abc", &default),
            None
        );
        let with_cookie = YtdlpOptions {
            use_youtube_cookie: true,
            ..YtdlpOptions::default()
        };
        assert_eq!(
            cookie_for_url(&config, "https://www.youtube.com/watch?v=abc", &with_cookie),
            Some(("SAPISID=youtube", ".youtube.com"))
        );
        assert_eq!(
            cookie_for_url(&config, "https://youtu.be/abc", &with_cookie),
            Some(("SAPISID=youtube", ".youtube.com"))
        );
        // Aucun cookie de source connue n'est envoyé à un autre site.
        assert_eq!(
            cookie_for_url(&config, "https://example.com/video", &with_cookie),
            None
        );
        // Un cookie TikTok ne part pas vers YouTube, et inversement.
        let youtube_only = MediaConfig::from_pairs([("YOUTUBE_COOKIE", "SAPISID=youtube")]);
        assert_eq!(
            cookie_for_url(
                &youtube_only,
                "https://www.tiktok.com/@a/video/1",
                &with_cookie
            ),
            None
        );
        let tiktok_only = MediaConfig::from_pairs([("TIKTOK_COOKIE", "sessionid=tiktok")]);
        assert_eq!(
            cookie_for_url(
                &tiktok_only,
                "https://www.youtube.com/watch?v=abc",
                &with_cookie
            ),
            None
        );
    }

    #[test]
    fn cookie_args_are_inserted_before_the_output() {
        let config = MediaConfig::from_pairs([
            ("TIKTOK_COOKIE", "sessionid=tiktok"),
            ("YOUTUBE_COOKIE", "SAPISID=youtube"),
        ]);
        let directory = tempfile::TempDir::new().unwrap();
        let url = "https://www.youtube.com/watch?v=abc";
        let default = YtdlpOptions::default();
        let mut args = build_ytdlp_args(&config, url, directory.path(), &default);
        add_source_cookie_args(&mut args, &config, url, directory.path(), &default).unwrap();
        assert!(
            !args.contains(&"--cookies".to_string()),
            "aucun cookie sans repli d'authentification : {args:?}"
        );

        let with_cookie = YtdlpOptions {
            use_youtube_cookie: true,
            ..YtdlpOptions::default()
        };
        add_source_cookie_args(&mut args, &config, url, directory.path(), &with_cookie).unwrap();
        let cookie_index = args
            .iter()
            .position(|argument| argument == "--cookies")
            .expect("--cookies ajouté");
        let output_index = args
            .iter()
            .position(|argument| argument == "-o")
            .expect("-o présent");
        assert!(cookie_index < output_index, "cookie avant -o : {args:?}");
        assert_eq!(
            args[cookie_index + 1],
            directory.path().join("cookies.txt").display().to_string()
        );
        let content = std::fs::read_to_string(directory.path().join("cookies.txt")).unwrap();
        assert!(content.contains(".youtube.com"));
        assert!(!content.contains(".tiktok.com"));

        let tiktok_url = "https://www.tiktok.com/@a/video/1";
        let mut tiktok_args = build_ytdlp_args(&config, tiktok_url, directory.path(), &default);
        add_source_cookie_args(
            &mut tiktok_args,
            &config,
            tiktok_url,
            directory.path(),
            &default,
        )
        .unwrap();
        assert!(tiktok_args.contains(&"--cookies".to_string()));
        let content = std::fs::read_to_string(directory.path().join("cookies.txt")).unwrap();
        assert!(content.contains(".tiktok.com"));
        assert!(!content.contains(".youtube.com"));
    }

    #[test]
    fn a_named_acquire_cookie_file_is_written_at_the_given_path() {
        let config = MediaConfig::from_pairs([("TIKTOK_COOKIE", "sessionid=tiktok")]);
        let directory = tempfile::TempDir::new().unwrap();
        let url = "https://www.tiktok.com/@a/video/1";
        let options = YtdlpOptions::default();
        let mut args = build_ytdlp_args(&config, url, directory.path(), &options);
        let cookie_path = directory.path().join("acquire-7-cookies.txt");

        add_source_cookie_args_named(&mut args, &config, url, &cookie_path, &options)
            .expect("cookie nommé");

        let cookie_index = args
            .iter()
            .position(|argument| argument == "--cookies")
            .expect("--cookies ajouté");
        assert_eq!(
            args[cookie_index + 1],
            cookie_path.display().to_string(),
            "le chemin écrit doit être celui du jar nommé"
        );
        let content = std::fs::read_to_string(&cookie_path).unwrap();
        assert!(content.contains(".tiktok.com"));
        assert!(
            !directory.path().join("cookies.txt").exists(),
            "le jar nommé ne doit pas écrire le cookies.txt classique"
        );
    }

    #[test]
    fn public_cdn_rejection_is_a_download_failure_with_its_status() {
        let forbidden = MediaError::with_raw(
            MediaErrorCode::PrivateOrAuthRequired,
            "la source a répondu HTTP 403 (https://v16.test/play.mp4)",
            "forbidden",
        );
        let classified = classify_public_tiktok_failure(forbidden);
        assert_eq!(classified.code(), MediaErrorCode::DownloadFailed);
        assert!(classified.message().contains("HTTP 403"));
        assert_eq!(classified.raw_message(), Some("forbidden"));

        let timeout = MediaError::new(MediaErrorCode::DownloadTimeout, "trop long");
        assert_eq!(classify_public_tiktok_failure(timeout.clone()), timeout);

        // Un contenu réellement privé signalé par yt-dlp reste classé privé.
        let private = MediaError::new(
            MediaErrorCode::PrivateOrAuthRequired,
            "ERROR: [tiktok] 123: Private video. Sign in if you've been granted access",
        );
        assert_eq!(classify_public_tiktok_failure(private.clone()), private);
    }

    #[test]
    fn keeps_the_ytdlp_failure_visible_when_the_page_has_no_media() {
        let page = html_page_error(200);
        let ytdlp = MediaError::new(
            MediaErrorCode::DownloadFailed,
            "impossible de lancer yt-dlp : programme introuvable",
        );
        let selected = web_fallback_error(page, ytdlp.clone());
        assert_eq!(selected.message(), ytdlp.message());

        // Une erreur de page plus prioritaire (fichier trop gros) reste remontée.
        let page = MediaError::new(MediaErrorCode::FileTooLarge, "trop gros");
        let selected = web_fallback_error(page.clone(), ytdlp);
        assert_eq!(selected, page);
    }

    #[test]
    fn recognizes_html_content_types_only() {
        assert!(is_html_content_type(Some("text/html; charset=utf-8")));
        assert!(is_html_content_type(Some("application/xhtml+xml")));
        assert!(!is_html_content_type(Some("image/jpeg")));
        assert!(!is_html_content_type(Some("video/mp4")));
        assert!(!is_html_content_type(None));
    }

    #[test]
    fn classifies_helpers() {
        assert_eq!(
            classify("https://www.youtube.com/watch?v=abc"),
            SourceKind::YouTube
        );
        assert!(is_youtube("https://youtu.be/abc"));
        assert_eq!(default_mime(MediaKind::Video), "video/mp4");
        assert_eq!(default_mime(MediaKind::Audio), "audio/mpeg");
        assert_eq!(default_mime(MediaKind::Image), "image/jpeg");
    }

    // Ce que protège ces tests : le découpage `Range` doit couvrir exactement
    // le fichier, sinon un segment manquant produirait un média tronqué et un
    // segment en double un fichier plus gros qu'annoncé.

    #[test]
    fn plans_contiguous_ranges_covering_the_whole_file() {
        for total in [
            RANGE_MIN_BYTES,
            RANGE_MIN_BYTES + 1,
            10 * BYTES_PER_MB,
            1_000_000_003,
        ] {
            for connections in [2_usize, 3, 4, 8] {
                let plan = ranged_download_plan(total, connections).expect("plan attendu");
                assert_eq!(plan.first().unwrap().0, 0, "le plan doit commencer à 0");
                assert_eq!(
                    plan.last().unwrap().1,
                    total - 1,
                    "le plan doit finir au dernier octet"
                );
                let mut covered = 0;
                let mut previous_end: Option<u64> = None;
                for (start, end) in &plan {
                    assert!(start <= end, "plage vide : {start}-{end}");
                    if let Some(previous_end) = previous_end {
                        assert_eq!(*start, previous_end + 1, "trou ou recouvrement");
                    }
                    covered += end - start + 1;
                    previous_end = Some(*end);
                }
                assert_eq!(covered, total);
                assert!(plan.len() <= connections);
                // Un segment trop petit coûterait plus en latence qu'il ne
                // rapporte : le plan ne descend jamais sous le seuil.
                for (start, end) in &plan {
                    assert!(
                        end - start + 1 >= MIN_RANGE_SEGMENT_BYTES,
                        "segment trop petit : {start}-{end}"
                    );
                }
            }
        }
    }

    #[test]
    fn keeps_the_sequential_stream_for_small_files_and_one_connection() {
        assert!(ranged_download_plan(RANGE_MIN_BYTES - 1, 4).is_none());
        assert!(ranged_download_plan(100 * BYTES_PER_MB, 1).is_none());
        assert!(ranged_download_plan(100 * BYTES_PER_MB, 0).is_none());
        let plan = ranged_download_plan(100 * BYTES_PER_MB, 4).expect("plan attendu");
        assert_eq!(plan.len(), 4);
        let small = ranged_download_plan(RANGE_MIN_BYTES, 8).expect("plan attendu");
        assert_eq!(small.len(), 4, "quatre segments d'un méga-octet minimum");
    }

    #[test]
    fn reads_range_support_and_length_from_response_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert!(!accept_ranges_bytes(&headers));
        assert_eq!(declared_content_length(&headers), None);

        headers.insert(
            reqwest::header::ACCEPT_RANGES,
            reqwest::header::HeaderValue::from_static("Bytes"),
        );
        headers.insert(
            reqwest::header::CONTENT_LENGTH,
            reqwest::header::HeaderValue::from_static("1048576"),
        );
        assert!(accept_ranges_bytes(&headers));
        assert_eq!(declared_content_length(&headers), Some(1_048_576));

        headers.insert(
            reqwest::header::ACCEPT_RANGES,
            reqwest::header::HeaderValue::from_static("none"),
        );
        assert!(!accept_ranges_bytes(&headers));

        headers.insert(
            reqwest::header::CONTENT_LENGTH,
            reqwest::header::HeaderValue::from_static("pas un nombre"),
        );
        assert_eq!(declared_content_length(&headers), None);
    }

    // Ce que protège ce test : un serveur qui annonce une taille au-delà du
    // plafond ne doit pas déclencher un découpage qui téléchargerait tout le
    // média avant de le rejeter ; le flux séquentiel applique le plafond octet
    // par octet.
    #[test]
    fn keeps_the_sequential_stream_above_the_size_cap() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT_RANGES,
            reqwest::header::HeaderValue::from_static("bytes"),
        );
        headers.insert(
            reqwest::header::CONTENT_LENGTH,
            reqwest::header::HeaderValue::from_static("8388608"),
        );
        let (declared, plan) =
            ranged_plan_for_response(&headers, 4, 16 * BYTES_PER_MB).expect("plan attendu");
        assert_eq!(declared, 8 * BYTES_PER_MB);
        assert_eq!(plan.len(), 4);
        assert!(ranged_plan_for_response(&headers, 4, 4 * BYTES_PER_MB).is_none());
        assert!(ranged_plan_for_response(&headers, 1, 16 * BYTES_PER_MB).is_none());

        headers.remove(reqwest::header::ACCEPT_RANGES);
        assert!(ranged_plan_for_response(&headers, 4, 16 * BYTES_PER_MB).is_none());
    }

    /// A DASH manifest of a picture and a sound in two files.
    const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"
     minBufferTime="PT1S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <Representation id="picture" codecs="avc1.64000d" bandwidth="500000" width="320" height="180">
        <BaseURL>video.mp4</BaseURL>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" contentType="audio">
      <Representation id="sound" codecs="mp4a.40.2" bandwidth="128000" audioSamplingRate="48000">
        <BaseURL>audio.m4a</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>
"#;

    /// yt-dlp merges a picture and a sound in two files as their dates say,
    /// with the arguments the server gives it: here from a DASH manifest on
    /// disk, the picture 0.5 s late in its file, the sound 80 ms after it in
    /// its own. The merged file starts with them, near zero.
    #[tokio::test]
    #[ignore = "nécessite yt-dlp et ffmpeg installés"]
    async fn a_merge_keeps_a_sound_apart_in_time_with_its_picture() {
        let config = MediaConfig::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.mp4");
        crate::sync_check::make_signal_source(&config, &source, 0.5, 0.58).await;
        let source = source.to_str().expect("utf-8 path");
        // Each track in its own file, keeping its dates.
        for (streams, name) in [("0:v", "video.mp4"), ("0:a", "audio.m4a")] {
            let to = dir.path().join(name);
            let to = to.to_str().expect("utf-8 path");
            let args = [
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-copyts",
                "-i",
                source,
                "-map",
                streams,
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                to,
            ];
            crate::sync_check::run(&config.tools.ffmpeg, &args).await;
        }
        let manifest = dir.path().join("manifest.mpd");
        std::fs::write(&manifest, MANIFEST).expect("manifest");
        let url = format!("file://{}", manifest.display());
        let temp = dir.path().join("download");
        std::fs::create_dir_all(&temp).expect("download folder");
        let options = YtdlpOptions {
            format_override: Some("bv+ba".to_string()),
            ..YtdlpOptions::default()
        };
        let mut args = vec!["--enable-file-urls".to_string()];
        args.extend(build_ytdlp_args(&config, &url, &temp, &options));
        let output = tokio::process::Command::new(&config.tools.ytdlp)
            .args(&args)
            .output()
            .await
            .expect("yt-dlp runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let merged = temp.join("download.mp4");
        let lag = crate::sync_check::picture_lag(&config, &merged).await;
        let sound = crate::sync_check::sound_start(&config, &merged).await;
        println!("merged: sound from {sound:.4} s, the picture {lag:+.4} s after the sound");
        assert!(
            lag.abs() <= 0.02,
            "the picture comes {lag} s after the sound"
        );
        // Moved with the picture to zero, not left at the dates of its file.
        assert!(sound < 0.3, "the merged sound starts at {sound} s");
    }
}
