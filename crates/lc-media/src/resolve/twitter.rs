//! Résolution X/Twitter : texte, variantes vidéo et photos via l'API
//! syndication, repli sur l'oEmbed public de X.

use serde_json::Value;

use lc_domain::MediaKind;

use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::html;
use crate::http;
use crate::source::{tweet_status_id, MediaSource, SourceKind};
use crate::tweet_card::{
    QuoteImageFocus, QuotedTweetContent, TweetCardContent, TweetPhoto, TweetVideo,
};

use super::{encode_query_component, ResolvedMedia};

/// Endpoint de l'API syndication de Twitter.
pub const SYNDICATION_ENDPOINT: &str = "https://cdn.syndication.twimg.com/tweet-result";

/// Page d'où part la requête de syndication dans un navigateur.
///
/// X sert `tweet-result` à l'iframe d'embed : la requête du serveur porte donc
/// le même `Referer`.
pub const SYNDICATION_REFERER: &str = "https://platform.twitter.com/";

/// Premier identifiant de tweet au format « snowflake » (4 novembre 2010).
///
/// En dessous, l'identifiant ne porte aucun horodatage.
const FIRST_SNOWFLAKE_ID: u64 = 29_700_859_247;

/// Origine des identifiants « snowflake », en millisecondes Unix.
const SNOWFLAKE_EPOCH_MS: u64 = 1_288_834_974_657;

/// Chiffres de la base 36, dans l'ordre de `Number.prototype.toString(36)`.
const RADIX36_DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Variante vidéo annoncée par Twitter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VideoVariant {
    /// URL du flux.
    pub url: String,
    /// Type MIME annoncé.
    pub content_type: String,
    /// Débit annoncé en bits/s.
    pub bitrate: Option<u64>,
}

/// Construit l'URL oEmbed d'un tweet.
///
/// L'API oEmbed n'est plus interrogée pour rendre une carte : le payload de
/// syndication contient déjà le texte et l'auteur. La fonction reste publique
/// pour les outils qui construisent encore cette URL.
pub fn build_oembed_url(endpoint: &str, tweet_url: &str, language: &str) -> String {
    let separator = if endpoint.contains('?') { '&' } else { '?' };
    format!(
        "{endpoint}{separator}url={}&omit_script=true&dnt=true&align=center&hide_thread=false&hide_media=false&lang={}",
        encode_query_component(tweet_url),
        encode_query_component(language)
    )
}

/// Construit l'URL de l'API syndication d'un tweet.
pub fn build_syndication_url(status_id: &str, language: &str) -> String {
    format!(
        "{SYNDICATION_ENDPOINT}?id={}&lang={}&token={}",
        encode_query_component(status_id),
        encode_query_component(language),
        encode_query_component(&syndication_token(status_id))
    )
}

/// Jeton que l'API de syndication attend pour un identifiant de tweet.
///
/// L'iframe d'embed de X le dérive de l'identifiant, côté client :
/// `(id / 1e15) * π` écrit en base 36, zéros et point retirés. Ce n'est pas un
/// secret — la valeur est reproductible à partir de l'identifiant seul — mais
/// un jeton constant (`token=1`) fait répondre 403.
///
/// Un identifiant qui n'est pas un nombre donne une chaîne vide.
pub fn syndication_token(status_id: &str) -> String {
    let Ok(id) = status_id.parse::<f64>() else {
        return String::new();
    };
    format_radix36(id / 1e15 * std::f64::consts::PI)
        .chars()
        .filter(|symbol| *symbol != '0' && *symbol != '.')
        .collect()
}

/// Écrit un flottant en base 36 comme `Number.prototype.toString(36)`.
///
/// Portage de `DoubleToRadixCString` (V8) : les chiffres de la partie
/// fractionnaire sont produits tant qu'ils pèsent plus que le pas local du
/// flottant, avec arrondi au plus proche et propagation de retenue. Réécrit ici
/// pour n'ajouter aucune dépendance.
fn format_radix36(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0".to_owned();
    }
    let mut integer = value.floor();
    let mut fraction = value - integer;
    // Pas local du flottant : en dessous, un chiffre de plus ne dit plus rien.
    let mut delta = (0.5 * (next_up(value) - value)).max(f64::from_bits(1));
    let mut decimals: Vec<u8> = Vec::new();
    while fraction >= delta {
        fraction *= 36.0;
        delta *= 36.0;
        // `fraction` valait moins de 1 avant la multiplication : le chiffre
        // tient toujours dans la base.
        let digit = fraction as usize;
        let Some(symbol) = RADIX36_DIGITS.get(digit) else {
            break;
        };
        decimals.push(*symbol);
        fraction -= digit as f64;
        let half_up = fraction > 0.5 || (fraction == 0.5 && digit % 2 == 1);
        if half_up && fraction + delta > 1.0 {
            round_up_radix36(&mut decimals, &mut integer);
            break;
        }
    }
    let mut out = String::new();
    let mut whole: Vec<u8> = Vec::new();
    while integer >= 1.0 {
        let rest = integer % 36.0;
        if let Some(symbol) = RADIX36_DIGITS.get(rest as usize) {
            whole.push(*symbol);
        }
        integer = (integer - rest) / 36.0;
    }
    if whole.is_empty() {
        out.push('0');
    } else {
        whole.reverse();
        out.push_str(&String::from_utf8_lossy(&whole));
    }
    if !decimals.is_empty() {
        out.push('.');
        out.push_str(&String::from_utf8_lossy(&decimals));
    }
    out
}

/// Ajoute 1 au dernier chiffre écrit, en propageant la retenue.
///
/// Quand la retenue traverse tous les chiffres fractionnaires, elle revient à
/// la partie entière.
fn round_up_radix36(decimals: &mut Vec<u8>, integer: &mut f64) {
    while let Some(last) = decimals.pop() {
        let next = RADIX36_DIGITS
            .iter()
            .position(|symbol| *symbol == last)
            .map_or(RADIX36_DIGITS.len(), |position| position + 1);
        if let Some(symbol) = RADIX36_DIGITS.get(next) {
            decimals.push(*symbol);
            return;
        }
        // Le chiffre débordait la base : il disparaît et la retenue continue.
    }
    *integer += 1.0;
}

/// Flottant immédiatement supérieur, pour mesurer le pas local.
///
/// N'est appelée que sur une valeur finie strictement positive, où incrémenter
/// la représentation binaire donne bien le flottant suivant.
fn next_up(value: f64) -> f64 {
    f64::from_bits(value.to_bits() + 1)
}

/// Date de publication (`AAAA-MM-JJ`) lue dans l'identifiant du tweet.
///
/// Depuis le 4 novembre 2010, X numérote les tweets en « snowflake » :
/// l'horodatage en millisecondes occupe les bits de poids fort. Un identifiant
/// antérieur n'en porte pas, et la fonction ne rend alors aucune date.
pub fn tweet_created_at_from_id(status_id: &str) -> Option<String> {
    let id: u64 = status_id.parse().ok()?;
    if id < FIRST_SNOWFLAKE_ID {
        return None;
    }
    let millis = (id >> 22).checked_add(SNOWFLAKE_EPOCH_MS)?;
    let days = i64::try_from(millis / 86_400_000).ok()?;
    let (year, month, day) = civil_from_days(days);
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Date civile d'un nombre de jours écoulés depuis le 1er janvier 1970.
///
/// Algorithme `civil_from_days` de Howard Hinnant, réécrit ici pour n'ajouter
/// aucune bibliothèque de dates. Sa branche des dates antérieures au
/// 1er janvier de l'an 1 est retirée : seuls des horodatages de tweets
/// arrivent ici, et le plus ancien est de novembre 2010.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = (days + 719_468).max(0);
    let era = shifted / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_position + 2) / 5 + 1;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// Nettoie le HTML de carte oEmbed (supprime scripts et iframes).
pub fn sanitize_card_html(payload_html: &str) -> String {
    html::sanitize_embed_html(payload_html).trim().to_string()
}

/// Résout un tweet : texte, auteur et média connu (vidéo, photo ou carte).
///
/// Une seule requête réseau est faite ici, sur l'API de syndication. Son
/// payload est conservé dans [`ResolvedMedia::syndication`] pour que le
/// téléchargement rende la carte sans refaire la requête. L'ancien appel
/// oEmbed (et son HTML jamais lu) a été supprimé : il ajoutait ~340 ms par
/// tweet.
pub async fn resolve_tweet(
    source: &MediaSource,
    config: &MediaConfig,
) -> MediaResult<ResolvedMedia> {
    let canonical_url = source.canonical_url.clone();
    let status_id = tweet_status_id(&canonical_url)
        .ok_or_else(|| MediaError::new(MediaErrorCode::InvalidMedia, "URL de tweet invalide"))?;
    let media = fetch_tweet_media(&status_id, &canonical_url, config).await;
    let selected = pick_variant(&media.video_variants).cloned();
    let (width, height) = match media.dimensions {
        Some((width, height)) => (Some(width), Some(height)),
        None => (None, None),
    };
    let has_video = selected.is_some();
    let kind = tweet_media_kind(has_video);
    // Une vidéo se télécharge telle quelle ; les photos et le texte deviennent
    // une carte rendue au téléchargement (media_url reste vide), sauf repli.
    let media_url = selected.as_ref().map(|variant| variant.url.clone());
    let mime = selected
        .as_ref()
        .map(|variant| variant.content_type.clone())
        .or_else(|| (kind == MediaKind::Image).then(|| "image/png".to_string()));
    let thumbnail_url = media
        .poster
        .clone()
        .or_else(|| media.photos.first().map(|photo| photo.source_url.clone()));
    let mut resolved = ResolvedMedia {
        source_kind: SourceKind::Twitter,
        canonical_url,
        source_hash: source.source_hash.clone(),
        // Un tweet n'a pas de titre : le texte de la publication (connu quand
        // l'API de syndication a répondu) en tient lieu ; l'auteur reste
        // disponible pour le repli « Post de <auteur> ».
        title: media.text,
        author: media.author_name,
        kind: Some(kind),
        thumbnail_url,
        // La carte HTML riche n'est plus utilisée par l'overlay ; le contenu
        // de la carte vient directement du payload de syndication.
        tweet_card: None,
        syndication: media.payload,
        media_url,
        mime,
        ..ResolvedMedia::from_source(source)
    };
    if width.is_some() || height.is_some() {
        resolved = resolved.with_dimensions(width, height);
    }
    Ok(resolved)
}

/// Nombre maximal de photos conservées pour une carte de tweet.
pub const MAX_TWEET_PHOTOS: usize = 4;

/// Type de média d'un tweet selon ce que l'API de syndication a annoncé.
///
/// Une vidéo reste une vidéo ; les photos (une à quatre) et le texte seul
/// deviennent une carte rendue au téléchargement, jouée comme une image.
pub fn tweet_media_kind(has_video: bool) -> MediaKind {
    if has_video {
        MediaKind::Video
    } else {
        MediaKind::Image
    }
}

/// URL d'une photo de tweet en taille originale (`?format=<ext>&name=orig`).
///
/// Les URL `pbs.twimg.com` servent une miniature par défaut : la forme
/// `name=orig` demande l'original. Toute autre URL est renvoyée telle quelle.
pub fn photo_original_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url.trim()) else {
        return url.to_string();
    };
    if parsed.host_str() != Some("pbs.twimg.com") {
        return url.to_string();
    }
    let extension = parsed
        .path()
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .filter(|extension| matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif"))
        .map(|extension| {
            if extension == "jpeg" {
                "jpg".to_string()
            } else {
                extension
            }
        })
        .unwrap_or_else(|| "jpg".to_string());
    let query = format!("format={extension}&name=orig");
    parsed.set_query(Some(&query));
    parsed.to_string()
}

/// Ce que la résolution d'un tweet retire du réseau (API syndication, puis
/// repli sur l'oEmbed public de X).
#[derive(Clone, Debug, Default)]
struct TweetMedia {
    /// Payload de syndication, conservé pour le rendu de la carte.
    payload: Option<Value>,
    /// Nom d'affichage de l'auteur.
    author_name: Option<String>,
    /// Variantes vidéo du tweet lui-même (jamais celles d'un tweet cité).
    video_variants: Vec<VideoVariant>,
    /// Rapport largeur/hauteur de la vidéo du tweet, si connue.
    video_aspect: Option<f32>,
    /// Dimensions annoncées.
    dimensions: Option<(u32, u32)>,
    /// Poster de la vidéo.
    poster: Option<String>,
    /// Texte du tweet, si l'API de syndication l'a donné.
    text: Option<String>,
    /// Photos du tweet (une seule ou grille façon X).
    photos: Vec<TweetPhoto>,
}

/// Récupère le payload de l'API syndication d'un tweet (aucune erreur levée).
pub(crate) async fn fetch_syndication_payload(
    config: &MediaConfig,
    status_id: &str,
) -> Option<Value> {
    let url = build_syndication_url(status_id, &config.resolve.language);
    let page = http::get_text(
        &config.download,
        &url,
        config.resolve.oembed_timeout,
        &[
            ("Accept", "application/json"),
            ("Referer", SYNDICATION_REFERER),
        ],
    )
    .await
    .ok()?;
    serde_json::from_str::<Value>(&page.body).ok()
}

/// Réponse de l'oEmbed public de X (`publish.x.com/oembed`).
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct TweetOEmbed {
    /// Nom d'affichage de l'auteur.
    pub author_name: Option<String>,
    /// URL du profil de l'auteur, d'où vient le `@handle`.
    pub author_url: Option<String>,
    /// Citation HTML qui porte le texte du tweet.
    pub html: Option<String>,
}

/// Récupère l'oEmbed public d'un tweet (aucune erreur levée).
///
/// C'est l'endpoint que X documente pour les sites tiers : il ne demande ni
/// clé ni compte, et il répond encore quand la syndication refuse.
pub(crate) async fn fetch_oembed_payload(
    config: &MediaConfig,
    tweet_url: &str,
) -> Option<TweetOEmbed> {
    let url = build_oembed_url(
        &config.resolve.twitter_oembed_endpoint,
        tweet_url,
        &config.resolve.language,
    );
    let page = http::get_text(
        &config.download,
        &url,
        config.resolve.oembed_timeout,
        &[("Accept", "application/json")],
    )
    .await
    .ok()?;
    serde_json::from_str::<TweetOEmbed>(&page.body).ok()
}

/// Texte et langue lus dans la citation HTML d'un oEmbed.
///
/// La citation a la forme `<blockquote …><p lang="en" dir="ltr">texte</p>&mdash;
/// Nom (@handle) <a …>date</a></blockquote>` : seul le `<p>` porte le texte du
/// tweet, le reste est la signature ajoutée par X.
pub fn oembed_tweet_text(quote: &str) -> Option<(String, Option<String>)> {
    let mut from = 0;
    loop {
        let open = html::find_ci(quote, "<p", from)?;
        let tag_end = open + quote.get(open..)?.find('>')?;
        let tag = quote.get(open..=tag_end)?;
        // `<p` ouvre aussi `<picture`, `<pre` ou `<path` : n'accepter que le
        // paragraphe lui-même.
        let paragraph = tag.get(2..3).is_some_and(|next| {
            next == ">" || next == "/" || next.starts_with(char::is_whitespace)
        });
        if !paragraph {
            from = tag_end + 1;
            continue;
        }
        let close = html::find_ci(quote, "</p>", tag_end)?;
        let language = html::attribute(tag, "lang")
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        let text = strip_quote_markup(quote.get(tag_end + 1..close)?);
        return (!text.is_empty()).then_some((text, language));
    }
}

/// Retire le balisage d'une citation oEmbed : `<br>` devient un saut de ligne,
/// les autres balises disparaissent et les entités sont décodées.
fn strip_quote_markup(inner: &str) -> String {
    let mut text = String::with_capacity(inner.len());
    let mut rest = inner;
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        let tag = &rest[start..];
        if html::find_ci(tag, "<br", 0) == Some(0) {
            text.push('\n');
        }
        match tag.find('>') {
            Some(end) => rest = &tag[end + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    text.push_str(rest);
    html::decode_html_entities(&text).trim().to_string()
}

/// `@handle` lu dans l'URL de profil d'un oEmbed.
fn oembed_author_handle(author_url: &str) -> Option<String> {
    let handle = author_url.trim_end_matches('/').rsplit('/').next()?.trim();
    let valid = !handle.is_empty()
        && handle
            .chars()
            .all(|symbol| symbol.is_ascii_alphanumeric() || symbol == '_');
    valid.then(|| handle.to_owned())
}

/// Reconstruit un payload de syndication à partir d'un oEmbed.
///
/// L'oEmbed ne donne ni photo, ni vidéo, ni avatar : la carte rendue est celle
/// d'un tweet texte. Le payload garde la forme de celui de la syndication pour
/// que le rendu de la carte, lui, ne change pas. La date vient de
/// l'identifiant, l'oEmbed ne la donnant que traduite.
pub fn syndication_from_oembed(oembed: &TweetOEmbed, status_id: &str) -> Option<Value> {
    let (text, language) = oembed_tweet_text(oembed.html.as_deref()?)?;
    let mut user = serde_json::Map::new();
    if let Some(name) = oembed
        .author_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        user.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    if let Some(handle) = oembed.author_url.as_deref().and_then(oembed_author_handle) {
        user.insert("screen_name".to_owned(), Value::String(handle));
    }
    let mut payload = serde_json::Map::new();
    payload.insert("text".to_owned(), Value::String(text));
    payload.insert("user".to_owned(), Value::Object(user));
    if let Some(language) = language {
        payload.insert("lang".to_owned(), Value::String(language));
    }
    if let Some(created_at) = tweet_created_at_from_id(status_id) {
        payload.insert("created_at".to_owned(), Value::String(created_at));
    }
    Some(Value::Object(payload))
}

async fn fetch_tweet_media(
    status_id: &str,
    canonical_url: &str,
    config: &MediaConfig,
) -> TweetMedia {
    let syndication = fetch_syndication_payload(config, status_id).await;
    // Repli : l'oEmbed public de X rend le texte et l'auteur, jamais le média.
    // Il remplace l'ancien repli vxtwitter, un tiers qui répond 403. Il n'est
    // interrogé que si la syndication n'a rien rendu.
    let oembed = match syndication {
        Some(_) => None,
        None => fetch_oembed_payload(config, canonical_url).await,
    };
    tweet_media_from_sources(syndication, oembed.as_ref(), status_id)
}

/// Choisit la source d'un tweet : la syndication d'abord, l'oEmbed ensuite.
///
/// Séparée de la récupération réseau pour que l'ordre des sources se teste
/// sans requête.
fn tweet_media_from_sources(
    syndication: Option<Value>,
    oembed: Option<&TweetOEmbed>,
    status_id: &str,
) -> TweetMedia {
    let mut media = TweetMedia::default();
    if let Some(value) = syndication {
        absorb_syndication_payload(&mut media, value);
        return media;
    }
    if let Some(value) = oembed.and_then(|oembed| syndication_from_oembed(oembed, status_id)) {
        absorb_syndication_payload(&mut media, value);
    }
    media
}

/// Remplit les métadonnées d'un tweet depuis un payload de syndication et
/// conserve le payload pour le rendu de la carte.
fn absorb_syndication_payload(media: &mut TweetMedia, value: Value) {
    media.video_variants = tweet_video_variants(&value);
    media.video_aspect = tweet_video_aspect(&value);
    media.dimensions = extract_dimensions(&value);
    media.poster = extract_poster(&value);
    media.text = extract_tweet_text(&value);
    media.photos = tweet_photos(&value);
    media.author_name = extract_author_name(&value);
    media.payload = Some(value);
}

/// Texte d'un tweet dans un payload de syndication (servira de titre).
pub fn extract_tweet_text(value: &Value) -> Option<String> {
    value
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Texte complet d'un tweet : `note_tweet.text` s'il est présent (tweets
/// longs), sinon `text`.
pub fn extract_full_tweet_text(value: &Value) -> Option<String> {
    let note = value
        .get("note_tweet")
        .and_then(|note| note.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    if note.is_some() {
        return note;
    }
    extract_tweet_text(value)
        .map(|text| trim_trailing_media_link(value, text))
        .filter(|text| !text.is_empty())
}

/// Coupe le texte au `display_text_range` du payload.
///
/// Twitter laisse dans `text` le lien `t.co` qui pointe vers le média joint ;
/// l'interface ne l'affiche pas, et une carte ne doit pas montrer cette URL.
fn trim_trailing_media_link(value: &Value, text: String) -> String {
    let Some(end) = value
        .get("display_text_range")
        .and_then(Value::as_array)
        .and_then(|range| range.get(1))
        .and_then(Value::as_u64)
    else {
        return text;
    };
    let end = usize::try_from(end).unwrap_or(usize::MAX);
    if end == 0 {
        // `[0, 0]` : le texte n'est que le lien `t.co` vers le média, X
        // n'affiche rien.
        return String::new();
    }
    if text.chars().count() <= end {
        return text;
    }
    text.chars()
        .take(end)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// Nom d'affichage de l'auteur d'un tweet.
pub fn extract_author_name(value: &Value) -> Option<String> {
    non_empty_str(value.get("user").and_then(|user| user.get("name")))
}

/// Identifiant (`@handle`) de l'auteur d'un tweet.
pub fn extract_author_handle(value: &Value) -> Option<String> {
    non_empty_str(value.get("user").and_then(|user| user.get("screen_name")))
}

/// Date de publication ISO 8601 annoncée par l'API de syndication.
pub fn extract_created_at(value: &Value) -> Option<String> {
    non_empty_str(value.get("created_at"))
}

/// Langue déclarée d'un tweet (`lang`), normalisée en minuscules.
pub fn extract_language(value: &Value) -> Option<String> {
    non_empty_str(value.get("lang")).map(|language| language.to_ascii_lowercase())
}

/// URL de l'avatar de l'auteur, en 400×400 quand Twitter utilise `_normal.`.
pub fn extract_avatar_url(value: &Value) -> Option<String> {
    let url = value
        .get("user")
        .and_then(|user| user.get("profile_image_url_https"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| url.starts_with("https://"))?;
    Some(url.replace("_normal.", "_400x400."))
}

/// Photos d'un tweet : `mediaDetails[]` de type `photo` (`media_url_https`),
/// sinon `photos[].url`. Dédupliquées, 4 au maximum.
pub fn tweet_photos(value: &Value) -> Vec<TweetPhoto> {
    let mut photos: Vec<TweetPhoto> = Vec::new();
    if let Some(details) = value.get("mediaDetails").and_then(Value::as_array) {
        for media in details {
            if media.get("type").and_then(Value::as_str) == Some("photo") {
                push_photo(
                    &mut photos,
                    media.get("media_url_https"),
                    media.get("original_info"),
                );
            }
        }
    }
    if photos.is_empty() {
        if let Some(list) = value.get("photos").and_then(Value::as_array) {
            for photo in list {
                push_photo(&mut photos, photo.get("url"), None);
            }
        }
    }
    photos
}

/// Ajoute une photo HTTPS dédupliquée, sans dépasser [`MAX_TWEET_PHOTOS`].
fn push_photo(photos: &mut Vec<TweetPhoto>, raw: Option<&Value>, original_info: Option<&Value>) {
    let Some(url) = https_url(raw) else {
        return;
    };
    if photos.len() < MAX_TWEET_PHOTOS && !photos.iter().any(|photo| photo.source_url == url) {
        photos.push(TweetPhoto {
            source_url: url,
            data: None,
            focus: parse_focus_rects(original_info),
        });
    }
}

/// URLs des photos d'un tweet (miniature et métadonnées).
pub fn collect_photos(value: &Value) -> Vec<String> {
    tweet_photos(value)
        .into_iter()
        .map(|photo| photo.source_url)
        .collect()
}

/// Variantes vidéo du tweet lui-même (premier niveau uniquement).
pub fn tweet_video_variants(value: &Value) -> Vec<VideoVariant> {
    let mut variants = Vec::new();
    if let Some(details) = value.get("mediaDetails").and_then(Value::as_array) {
        for media in details {
            if media.get("type").and_then(Value::as_str) == Some("video") {
                collect_variants_into(media, &mut variants, 0);
            }
        }
    }
    dedupe_variants(variants)
}

/// Rapport largeur/hauteur de la vidéo du tweet, si connue.
pub fn tweet_video_aspect(value: &Value) -> Option<f32> {
    media_video_aspect(value)
}

/// Variantes vidéo du tweet cité (premier niveau de la citation uniquement).
pub fn quoted_tweet_video_variants(value: &Value) -> Vec<VideoVariant> {
    value
        .get("quoted_tweet")
        .map(tweet_video_variants)
        .unwrap_or_default()
}

/// Rapport largeur/hauteur de la vidéo du tweet cité, si connue.
pub fn quoted_tweet_video_aspect(value: &Value) -> Option<f32> {
    value.get("quoted_tweet").and_then(media_video_aspect)
}

/// Rapport largeur/hauteur d'une vidéo annoncée dans `mediaDetails`.
fn media_video_aspect(value: &Value) -> Option<f32> {
    let details = value.get("mediaDetails").and_then(Value::as_array)?;
    for media in details {
        if media.get("type").and_then(Value::as_str) != Some("video") {
            continue;
        }
        if let Some(aspect) = media
            .get("video_info")
            .and_then(|info| info.get("aspect_ratio"))
            .and_then(Value::as_array)
        {
            if aspect.len() == 2 {
                let width = aspect[0].as_f64().unwrap_or_default();
                let height = aspect[1].as_f64().unwrap_or_default();
                if width > 0.0 && height > 0.0 {
                    return Some((width / height) as f32);
                }
            }
        }
        if let Some(info) = media.get("original_info") {
            let width = info
                .get("width")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let height = info
                .get("height")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            if width > 0 && height > 0 {
                return Some(width as f32 / height as f32);
            }
        }
    }
    None
}

/// Contenu d'une carte tweet construit depuis un payload syndication.
pub fn tweet_card_content(value: &Value) -> TweetCardContent {
    TweetCardContent {
        author_name: extract_author_name(value).unwrap_or_default(),
        author_handle: extract_author_handle(value).unwrap_or_default(),
        text: extract_full_tweet_text(value).unwrap_or_default(),
        source_language: extract_language(value),
        translation_label: None,
        created_at: extract_created_at(value),
        avatar: None,
        photos: tweet_photos(value),
        video: tweet_video_aspect(value).map(|aspect| TweetVideo { aspect }),
        quoted: quoted_tweet_content(value),
        reply_parent: reply_parent_content(value),
    }
}

/// Contenu du tweet cité (`quoted_tweet`) d'un payload syndication.
///
/// `None` quand le payload ne cite aucun tweet, ou quand la citation ne porte
/// ni auteur, ni texte, ni média.
pub fn quoted_tweet_content(value: &Value) -> Option<QuotedTweetContent> {
    let quoted = value.get("quoted_tweet")?;
    let author_name = extract_author_name(quoted).unwrap_or_default();
    let author_handle = extract_author_handle(quoted).unwrap_or_default();
    let text = extract_full_tweet_text(quoted).unwrap_or_default();
    let video = quoted_tweet_video_aspect(value).map(|aspect| TweetVideo { aspect });
    // Une vidéo citée remplace ses photos : le poster ne sert qu'au repli quand
    // la vidéo n'a pas pu être téléchargée.
    let images = if video.is_some() {
        Vec::new()
    } else {
        quoted_tweet_images(value)
    };
    if author_name.is_empty()
        && author_handle.is_empty()
        && text.is_empty()
        && images.is_empty()
        && video.is_none()
    {
        return None;
    }
    Some(QuotedTweetContent {
        author_name,
        author_handle,
        text,
        source_language: extract_language(quoted),
        translation_label: None,
        created_at: extract_created_at(quoted),
        images,
        video,
    })
}

/// Contenu du tweet auquel répond `value`, lu dans son objet `parent`.
///
/// L'API de syndication joint le parent au payload d'une réponse : aucune
/// requête supplémentaire n'est nécessaire. `None` quand le payload n'est pas
/// une réponse, quand le parent n'est plus disponible (supprimé, protégé) ou
/// quand il ne porte ni auteur, ni texte, ni média.
pub fn reply_parent_content(value: &Value) -> Option<QuotedTweetContent> {
    let parent = value.get("parent")?;
    let author_name = extract_author_name(parent).unwrap_or_default();
    let author_handle = extract_author_handle(parent).unwrap_or_default();
    let text = extract_full_tweet_text(parent).unwrap_or_default();
    // Le bloc du parent n'a pas de zone vidéo : une vidéo y est représentée
    // par son poster, comme le repli d'une citation vidéo.
    let mut images = tweet_photos(parent);
    if images.is_empty() {
        if let Some(poster) = extract_poster(parent) {
            images.push(TweetPhoto {
                source_url: poster,
                data: None,
                focus: Vec::new(),
            });
        }
    }
    if author_name.is_empty() && author_handle.is_empty() && text.is_empty() && images.is_empty() {
        return None;
    }
    Some(QuotedTweetContent {
        author_name,
        author_handle,
        text,
        source_language: extract_language(parent),
        translation_label: None,
        created_at: extract_created_at(parent),
        images,
        video: None,
    })
}

/// Photos du tweet cité, dans l'ordre du payload, avec leurs recadrages.
///
/// Retourne au plus [`MAX_TWEET_PHOTOS`] photos ; une vidéo citée fournit son
/// poster en repli pour que le bloc de citation garde une vignette. Les octets
/// PNG sont récupérés plus tard, au téléchargement du média.
pub fn quoted_tweet_images(value: &Value) -> Vec<TweetPhoto> {
    let Some(quoted) = value.get("quoted_tweet") else {
        return Vec::new();
    };
    let mut images = tweet_photos(quoted);
    if images.is_empty() {
        if let Some(poster) = extract_poster(quoted) {
            images.push(TweetPhoto {
                source_url: poster,
                data: None,
                focus: Vec::new(),
            });
        }
    }
    images
}

/// Lit `original_info.focus_rects` en rectangles relatifs (0.0 à 1.0).
fn parse_focus_rects(original_info: Option<&Value>) -> Vec<QuoteImageFocus> {
    let Some(info) = original_info else {
        return Vec::new();
    };
    let Some(rects) = info.get("focus_rects").and_then(Value::as_array) else {
        return Vec::new();
    };
    let field = |rect: &Value, name: &str| -> Option<u32> {
        let value = rect.get(name).and_then(Value::as_u64)?;
        u32::try_from(value).ok()
    };
    let parsed: Vec<(u32, u32, u32, u32)> = rects
        .iter()
        .filter_map(|rect| {
            Some((
                field(rect, "x")?,
                field(rect, "y")?,
                field(rect, "w")?,
                field(rect, "h")?,
            ))
        })
        .filter(|(_, _, width, height)| *width > 0 && *height > 0)
        .collect();
    if parsed.is_empty() {
        return Vec::new();
    }
    // Les dimensions déclarées priment ; à défaut, le plus grand rectangle
    // couvre l'image entière.
    let declared = |name: &str| {
        info.get(name)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
    };
    let width = declared("width").unwrap_or_else(|| {
        parsed
            .iter()
            .map(|(x, _, rect_width, _)| x + rect_width)
            .max()
            .unwrap_or(0)
    });
    let height = declared("height").unwrap_or_else(|| {
        parsed
            .iter()
            .map(|(_, y, _, rect_height)| y + rect_height)
            .max()
            .unwrap_or(0)
    });
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let (width, height) = (width as f32, height as f32);
    parsed
        .iter()
        .map(|(x, y, rect_width, rect_height)| QuoteImageFocus {
            x: *x as f32 / width,
            y: *y as f32 / height,
            width: *rect_width as f32 / width,
            height: *rect_height as f32 / height,
        })
        .collect()
}

/// Chaîne non vide d'une valeur JSON optionnelle.
fn non_empty_str(raw: Option<&Value>) -> Option<String> {
    raw.and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// URL HTTPS non vide d'une valeur JSON optionnelle.
fn https_url(raw: Option<&Value>) -> Option<String> {
    raw.and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| url.starts_with("https://"))
        .map(str::to_owned)
}

/// Poster of the tweet's video in a syndication payload: `video.poster`, else
/// the picture of the first media.
pub fn extract_poster(value: &Value) -> Option<String> {
    let https = |raw: Option<&Value>| {
        raw.and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| url.starts_with("https://"))
            .map(str::to_owned)
    };
    https(value.get("video").and_then(|video| video.get("poster"))).or_else(|| {
        https(
            value
                .get("mediaDetails")
                .and_then(Value::as_array)
                .and_then(|details| details.first())
                .and_then(|media| media.get("media_url_https")),
        )
    })
}

/// Collecte récursivement les variantes vidéo d'un payload syndication.
pub fn collect_variants(value: &Value) -> Vec<VideoVariant> {
    let mut variants = Vec::new();
    collect_variants_into(value, &mut variants, 0);
    dedupe_variants(variants)
}

fn collect_variants_into(value: &Value, variants: &mut Vec<VideoVariant>, depth: usize) {
    if depth > 6 {
        return;
    }
    match value {
        Value::Object(map) => {
            for key in ["video_info", "video"] {
                if let Some(info) = map.get(key) {
                    if let Some(array) = info.get("variants").and_then(Value::as_array) {
                        for item in array {
                            if let Some(variant) = parse_variant(item) {
                                variants.push(variant);
                            }
                        }
                    }
                }
            }
            for child in map.values() {
                collect_variants_into(child, variants, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_variants_into(child, variants, depth + 1);
            }
        }
        _ => {}
    }
}

fn parse_variant(item: &Value) -> Option<VideoVariant> {
    let url = item
        .get("url")
        .or_else(|| item.get("src"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if url.is_empty() {
        return None;
    }
    let content_type = item
        .get("content_type")
        .or_else(|| item.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| infer_content_type(&url))
        .to_string();
    let bitrate = item.get("bitrate").and_then(Value::as_u64);
    Some(VideoVariant {
        url,
        content_type,
        bitrate,
    })
}

/// Déduplique les variantes en gardant le meilleur débit par URL.
pub fn dedupe_variants(variants: Vec<VideoVariant>) -> Vec<VideoVariant> {
    let mut deduped: Vec<VideoVariant> = Vec::new();
    for variant in variants {
        match deduped.iter_mut().find(|known| known.url == variant.url) {
            Some(known) => {
                if variant.bitrate.unwrap_or_default() > known.bitrate.unwrap_or_default() {
                    *known = variant;
                }
            }
            None => deduped.push(variant),
        }
    }
    deduped
}

/// Choisit la meilleure variante : MP4 au débit maximal, sinon HLS, sinon la première.
pub fn pick_variant(variants: &[VideoVariant]) -> Option<&VideoVariant> {
    let mut mp4: Vec<&VideoVariant> = variants
        .iter()
        .filter(|variant| variant.content_type.contains("mp4"))
        .collect();
    mp4.sort_by_key(|variant| std::cmp::Reverse(variant.bitrate.unwrap_or_default()));
    if let Some(best) = mp4.first() {
        return Some(*best);
    }
    if let Some(hls) = variants
        .iter()
        .find(|variant| variant.content_type.contains("mpegurl") || variant.url.contains(".m3u8"))
    {
        return Some(hls);
    }
    variants.first()
}

/// Extrait les dimensions annoncées (`original_info` ou `aspect_ratio`).
pub fn extract_dimensions(value: &Value) -> Option<(u32, u32)> {
    let mut dimensions = None;
    find_dimensions(value, &mut dimensions, 0);
    dimensions
}

fn find_dimensions(value: &Value, out: &mut Option<(u32, u32)>, depth: usize) {
    if depth > 6 || out.is_some() {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(info) = map.get("original_info") {
                let width = info
                    .get("width")
                    .and_then(Value::as_u64)
                    .unwrap_or_default() as u32;
                let height = info
                    .get("height")
                    .and_then(Value::as_u64)
                    .unwrap_or_default() as u32;
                if width > 0 && height > 0 {
                    *out = Some((width, height));
                    return;
                }
            }
            if let Some(aspect) = map.get("aspect_ratio").and_then(Value::as_array) {
                if aspect.len() == 2 {
                    let width = aspect[0].as_f64().unwrap_or_default();
                    let height = aspect[1].as_f64().unwrap_or_default();
                    if width > 0.0 && height > 0.0 {
                        *out = Some((width.round() as u32, height.round() as u32));
                        return;
                    }
                }
            }
            for child in map.values() {
                find_dimensions(child, out, depth + 1);
            }
        }
        Value::Array(array) => {
            for child in array {
                find_dimensions(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn infer_content_type(url: &str) -> &'static str {
    if url.contains(".m3u8") {
        "application/x-mpegURL"
    } else if url.contains(".m4a") {
        "audio/mp4"
    } else {
        "video/mp4"
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn builds_oembed_and_syndication_urls() {
        let oembed = build_oembed_url(
            "https://publish.twitter.com/oembed",
            "https://x.com/user/status/123",
            "fr",
        );
        assert!(oembed.starts_with("https://publish.twitter.com/oembed?url="));
        assert!(oembed.contains("omit_script=true"));
        assert!(oembed.contains("lang=fr"));
        let syndication = build_syndication_url("123", "fr");
        assert_eq!(
            syndication,
            "https://cdn.syndication.twimg.com/tweet-result?id=123&lang=fr&token=138spvehogpo"
        );
    }

    /// Jetons relevés dans l'iframe d'embed de X (`token=6dq1a2xwd93` pour le
    /// tweet 20) et reproduits par `Number.prototype.toString(36)`.
    const TOKEN_FIXTURES: [(&str, &str); 20] = [
        ("20", "6dq1a2xwd93"),
        ("1", "bhi2ay3f28n"),
        ("99", "vl4oc3ref6"),
        ("1234567890", "6iio5bzbwyw"),
        ("29700859247", "4cpz7ioa439"),
        ("1000000000000000", "353i5ab8p5f"),
        ("1465534431423459329", "3jw41eyj2q"),
        ("1700000000000000001", "44cpgxmyurn"),
        ("1790555395041472600", "4c971lepf1"),
        ("1856189000000000000", "4hze1325e5x"),
        ("999999999999999999", "2f9lc2ug9mm"),
        ("1111111111111111111", "2oynpf5u2p5"),
        ("1234567890123456789", "2zqic77uqyk"),
        ("1900000000000000000", "4ltxr9b3f"),
        ("1600000000000000000", "3vmjqiybmlu"),
        ("1500000000000000001", "3mwe49oefy"),
        ("1400000000000000000", "3e689pl16a2"),
        ("1300000000000000000", "35g2jawdy47"),
        ("1200000000000000000", "2wpwsw7qpyd"),
        ("1100000000000000000", "2nzr2hj3hsi"),
    ];

    #[test]
    fn derives_the_token_the_embed_sends() {
        for (status_id, expected) in TOKEN_FIXTURES {
            assert_eq!(syndication_token(status_id), expected, "id {status_id}");
        }
    }

    #[test]
    fn token_keeps_only_base36_digits_without_zero() {
        for (status_id, _) in TOKEN_FIXTURES {
            let token = syndication_token(status_id);
            assert!(!token.is_empty(), "id {status_id}");
            assert!(
                token
                    .chars()
                    .all(|symbol| symbol.is_ascii_digit() && symbol != '0'
                        || symbol.is_ascii_lowercase()),
                "id {status_id} : {token}"
            );
        }
        assert_eq!(syndication_token("pas-un-nombre"), "");
    }

    #[test]
    fn a_token_is_empty_for_anything_that_is_not_a_tweet_id() {
        // `parse::<f64>()` accepte bien plus que des chiffres : chacune de ces
        // valeurs doit retomber sur la garde de `format_radix36`, jamais sur
        // un jeton inventé.
        for odd in ["", "0", "-1", "-1700000000000000001", "inf", "-inf", "NaN"] {
            assert_eq!(syndication_token(odd), "", "jeton pour {odd:?}");
        }
    }

    /// Jours écoulés depuis le 1er janvier 1970 et leur date civile, pris sur
    /// les bissextiles, les fins de mois et les deux côtés de l'époque.
    const CIVIL_FIXTURES: [(i64, &str); 33] = [
        (-719162, "0001-01-01"),
        (-500000, "0601-01-18"),
        (-135140, "1600-01-01"),
        (-36524, "1870-01-01"),
        (-25567, "1900-01-01"),
        (-1096, "1967-01-01"),
        (-366, "1968-12-31"),
        (-365, "1969-01-01"),
        (-1, "1969-12-31"),
        (0, "1970-01-01"),
        (1, "1970-01-02"),
        (59, "1970-03-01"),
        (60, "1970-03-02"),
        (365, "1971-01-01"),
        (366, "1971-01-02"),
        (10957, "2000-01-01"),
        (10958, "2000-01-02"),
        (11016, "2000-02-29"),
        (11017, "2000-03-01"),
        (13513, "2006-12-31"),
        (15340, "2012-01-01"),
        (16436, "2015-01-01"),
        (17167, "2017-01-01"),
        (18993, "2022-01-01"),
        (19358, "2023-01-01"),
        (19359, "2023-01-02"),
        (19723, "2024-01-01"),
        (19753, "2024-01-31"),
        (19783, "2024-03-01"),
        (20089, "2025-01-01"),
        (50000, "2106-11-24"),
        (100000, "2243-10-17"),
        (2932896, "9999-12-31"),
    ];

    #[test]
    fn civil_dates_match_the_gregorian_calendar() {
        for (days, expected) in CIVIL_FIXTURES {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(
                format!("{year:04}-{month:02}-{day:02}"),
                expected,
                "jour {days}"
            );
        }
    }

    #[test]
    fn civil_dates_advance_one_day_at_a_time() {
        // Un jour de plus avance d'exactement un jour, bissextiles et
        // changements de siècle compris.
        for start in [-719_162_i64, -25_567, -1, 11_015, 19_752, 2_932_895] {
            let mut previous = civil_from_days(start);
            for days in start + 1..start + 400 {
                let current = civil_from_days(days);
                assert!(
                    current > previous,
                    "jour {days} : {current:?} ne suit pas {previous:?}"
                );
                assert!((1..=12).contains(&current.1), "jour {days} : {current:?}");
                assert!((1..=31).contains(&current.2), "jour {days} : {current:?}");
                previous = current;
            }
        }
    }

    #[test]
    fn reads_the_publication_date_in_the_tweet_id() {
        assert_eq!(
            tweet_created_at_from_id("1465534431423459329").as_deref(),
            Some("2021-11-30")
        );
        assert_eq!(
            tweet_created_at_from_id("1790555395041472600").as_deref(),
            Some("2024-05-15")
        );
        assert_eq!(
            tweet_created_at_from_id("1700000000000000001").as_deref(),
            Some("2023-09-08")
        );
        // Antérieur au format « snowflake » : aucun horodatage à lire.
        assert_eq!(tweet_created_at_from_id("20"), None);
        assert_eq!(tweet_created_at_from_id("29700859246"), None);
        assert_eq!(
            tweet_created_at_from_id("29700859247").as_deref(),
            Some("2010-11-04")
        );
        assert_eq!(tweet_created_at_from_id("pas-un-nombre"), None);
    }

    /// Citation telle que `publish.x.com/oembed` la rend pour le tweet 20.
    const OEMBED_QUOTE: &str = concat!(
        r#"<blockquote class="twitter-tweet" data-lang="fr" data-dnt="true">"#,
        r#"<p lang="EN" dir="ltr">just setting up<br>my &amp; twttr"#,
        r#" <a href="https://t.co/x">pic</a></p>"#,
        r#"&mdash; jack (@jack) <a href="https://x.com/jack/status/20">21 mars 2006</a>"#,
        "</blockquote>

"
    );

    #[test]
    fn reads_text_and_language_from_an_oembed_quote() {
        let (text, language) = oembed_tweet_text(OEMBED_QUOTE).unwrap();
        // `<br>` devient un saut de ligne, `&amp;` est décodé, la signature
        // « &mdash; jack (@jack) » et les balises disparaissent.
        assert_eq!(
            text,
            "just setting up
my & twttr pic"
        );
        assert_eq!(language.as_deref(), Some("en"));
        assert!(oembed_tweet_text("<blockquote>sans paragraphe</blockquote>").is_none());
        assert!(oembed_tweet_text(r#"<p lang="fr"> </p>"#).is_none());
        // Un paragraphe sans attribut reste un paragraphe, sans langue.
        let (text, language) = oembed_tweet_text("<p>bonjour</p>").unwrap();
        assert_eq!(text, "bonjour");
        assert_eq!(language, None);
        // `<pre>` ouvre aussi par `<p` : le texte vient bien du paragraphe.
        let (text, _) = oembed_tweet_text("<pre>code</pre><p>bonjour</p>").unwrap();
        assert_eq!(text, "bonjour");
        // `<picture>` n'est pas un paragraphe : le texte reste celui du `<p>`.
        let (text, language) =
            oembed_tweet_text(r#"<picture><source></picture><p lang="fr">bonjour</p>"#).unwrap();
        assert_eq!(text, "bonjour");
        assert_eq!(language.as_deref(), Some("fr"));
    }

    #[test]
    fn strips_markup_before_decoding_entities() {
        // Une balise réelle disparaît ; la même balise échappée par X reste du
        // texte. L'ordre compte : décoder d'abord ferait d'un `&lt;script&gt;`
        // du balisage, que le retrait suivant avalerait.
        let (text, _) = oembed_tweet_text(
            r#"<p lang="fr"><b>gras</b> et &lt;b&gt;pas gras&lt;/b&gt; &#60;ok&#62;</p>"#,
        )
        .unwrap();
        assert_eq!(text, "gras et <b>pas gras</b> <ok>");
    }

    #[test]
    fn builds_a_syndication_payload_from_an_oembed() {
        let oembed = TweetOEmbed {
            author_name: Some("jack".to_owned()),
            author_url: Some("https://x.com/jack".to_owned()),
            html: Some(OEMBED_QUOTE.to_owned()),
        };
        let payload = syndication_from_oembed(&oembed, "1700000000000000001").unwrap();
        // Le payload se relit avec les mêmes extracteurs que la syndication.
        assert_eq!(
            extract_full_tweet_text(&payload).as_deref(),
            Some(
                "just setting up
my & twttr pic"
            )
        );
        assert_eq!(extract_author_name(&payload).as_deref(), Some("jack"));
        assert_eq!(extract_author_handle(&payload).as_deref(), Some("jack"));
        assert_eq!(extract_created_at(&payload).as_deref(), Some("2023-09-08"));
        assert_eq!(extract_language(&payload).as_deref(), Some("en"));
        // L'oEmbed ne porte ni photo ni vidéo : la carte reste un tweet texte.
        assert!(tweet_photos(&payload).is_empty());
        assert!(tweet_video_variants(&payload).is_empty());
        assert_eq!(tweet_media_kind(false), MediaKind::Image);
    }

    #[test]
    fn syndication_wins_over_the_oembed_fallback() {
        let oembed = TweetOEmbed {
            author_name: Some("jack".to_owned()),
            author_url: Some("https://x.com/jack".to_owned()),
            html: Some(OEMBED_QUOTE.to_owned()),
        };
        let syndication = serde_json::json!({
            "text": "texte de syndication",
            "user": { "name": "LiveChat", "screen_name": "livechat" },
        });

        // La syndication a répondu : l'oEmbed n'est pas relu.
        let media =
            tweet_media_from_sources(Some(syndication), Some(&oembed), "1700000000000000001");
        assert_eq!(media.text.as_deref(), Some("texte de syndication"));
        assert_eq!(media.author_name.as_deref(), Some("LiveChat"));

        // La syndication a refusé : le texte vient de l'oEmbed.
        let media = tweet_media_from_sources(None, Some(&oembed), "1700000000000000001");
        assert_eq!(
            media.text.as_deref(),
            Some("just setting up\nmy & twttr pic")
        );
        assert_eq!(media.author_name.as_deref(), Some("jack"));
        assert!(media.payload.is_some());

        // Les deux sources muettes : rien à rendre, et aucune panique.
        let media = tweet_media_from_sources(None, None, "1700000000000000001");
        assert_eq!(media.text, None);
        assert_eq!(media.author_name, None);
        assert!(media.payload.is_none());
    }

    #[test]
    fn ignores_an_oembed_without_a_usable_quote() {
        let empty = TweetOEmbed::default();
        assert!(syndication_from_oembed(&empty, "1700000000000000001").is_none());
        let handles = TweetOEmbed {
            author_name: Some("  ".to_owned()),
            author_url: Some("https://x.com/".to_owned()),
            html: Some(r#"<p lang="fr" dir="ltr">bonjour</p>"#.to_owned()),
        };
        let payload = syndication_from_oembed(&handles, "20").unwrap();
        // Auteur vide, URL sans handle et identifiant sans date : seuls le
        // texte et la langue restent.
        assert_eq!(extract_author_name(&payload), None);
        assert_eq!(extract_author_handle(&payload), None);
        assert_eq!(extract_created_at(&payload), None);
        assert_eq!(
            extract_full_tweet_text(&payload).as_deref(),
            Some("bonjour")
        );
    }

    #[test]
    fn extracts_and_normalizes_the_declared_language() {
        let value: Value = serde_json::from_str(r#"{"lang":"FR"}"#).unwrap();
        assert_eq!(extract_language(&value).as_deref(), Some("fr"));
        let blank: Value = serde_json::from_str(r#"{"lang":"  "}"#).unwrap();
        assert_eq!(extract_language(&blank), None);
        let missing: Value = serde_json::from_str(r#"{"id_str":"1"}"#).unwrap();
        assert_eq!(extract_language(&missing), None);
    }

    #[test]
    fn collects_and_dedupes_variants() {
        let payload: Value = serde_json::from_str(
            r#"{
                "id_str": "123",
                "video": {"variants": [
                    {"src": "https://video.twimg.com/a.mp4", "type": "video/mp4", "bitrate": 100},
                    {"url": "https://video.twimg.com/a.mp4", "content_type": "video/mp4", "bitrate": 900},
                    {"url": "https://video.twimg.com/b.m3u8", "content_type": "application/x-mpegURL"}
                ]},
                "quoted_tweet": {"mediaDetails": [
                    {"video_info": {"variants": [{"url": "https://video.twimg.com/c.mp4", "content_type": "video/mp4", "bitrate": 500}]},
                     "original_info": {"width": 1080, "height": 1920}}
                ]}
            }"#,
        )
        .unwrap();
        let variants = collect_variants(&payload);
        assert_eq!(variants.len(), 3);
        let best = pick_variant(&variants).unwrap();
        assert_eq!(best.url, "https://video.twimg.com/a.mp4");
        assert_eq!(best.bitrate, Some(900));
        assert_eq!(extract_dimensions(&payload), Some((1080, 1920)));
    }

    #[test]
    fn picks_hls_when_no_mp4_and_first_otherwise() {
        let hls = vec![VideoVariant {
            url: "https://video.twimg.com/x.m3u8".to_string(),
            content_type: "application/x-mpegURL".to_string(),
            bitrate: None,
        }];
        assert_eq!(
            pick_variant(&hls).unwrap().url,
            "https://video.twimg.com/x.m3u8"
        );
        let none = vec![VideoVariant {
            url: "https://video.twimg.com/y.webm".to_string(),
            content_type: "video/webm".to_string(),
            bitrate: None,
        }];
        assert_eq!(
            pick_variant(&none).unwrap().url,
            "https://video.twimg.com/y.webm"
        );
        assert!(pick_variant(&[]).is_none());
    }

    #[test]
    fn sanitizes_card_html() {
        let cleaned = sanitize_card_html(
            r#"<blockquote>Bonjour<script>alert(1)</script><iframe src="x"></iframe></blockquote>"#,
        );
        assert!(cleaned.contains("Bonjour"));
        assert!(!cleaned.contains("script"));
        assert!(!cleaned.contains("iframe"));
    }

    #[test]
    fn finds_the_video_poster() {
        let payload = serde_json::json!({
            "video": {"poster": "https://pbs.twimg.com/poster.jpg"},
            "mediaDetails": [{"media_url_https": "https://pbs.twimg.com/media.jpg"}]
        });
        assert_eq!(
            extract_poster(&payload).as_deref(),
            Some("https://pbs.twimg.com/poster.jpg")
        );
        let details_only = serde_json::json!({
            "mediaDetails": [{"media_url_https": "https://pbs.twimg.com/media.jpg"}]
        });
        assert_eq!(
            extract_poster(&details_only).as_deref(),
            Some("https://pbs.twimg.com/media.jpg")
        );
        let insecure = serde_json::json!({"video": {"poster": "http://pbs.twimg.com/p.jpg"}});
        assert_eq!(extract_poster(&insecure), None);
    }

    #[test]
    fn extracts_the_tweet_text_ignoring_blank_values() {
        let payload = serde_json::json!({
            "id_str": "123",
            "text": "Regardez ce chat trop mignon !\nSuite du tweet…",
            "user": {"name": "Jeanne"}
        });
        assert_eq!(
            extract_tweet_text(&payload).as_deref(),
            Some("Regardez ce chat trop mignon !\nSuite du tweet…")
        );
        assert_eq!(
            extract_tweet_text(&serde_json::json!({"text": "   "})),
            None
        );
        assert_eq!(extract_tweet_text(&serde_json::json!({})), None);
        assert_eq!(extract_tweet_text(&serde_json::json!({"text": 42})), None);
    }

    const PHOTO_FIXTURE: &str = include_str!("../../tests/fixtures/twitter_syndication_photo.json");
    const TEXT_FIXTURE: &str = include_str!("../../tests/fixtures/twitter_syndication_text.json");
    const VIDEO_FIXTURE: &str = include_str!("../../tests/fixtures/twitter_syndication_video.json");
    const QUOTE_FIXTURE: &str = include_str!("../../tests/fixtures/twitter_syndication_quote.json");
    const REPLY_FIXTURE: &str = include_str!("../../tests/fixtures/twitter_syndication_reply.json");
    const REPLY_TEXT_FIXTURE: &str =
        include_str!("../../tests/fixtures/twitter_syndication_reply_text.json");
    const REPLY_THREAD_FIXTURE: &str =
        include_str!("../../tests/fixtures/twitter_syndication_reply_thread.json");

    fn fixture(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn collects_photos_from_the_syndication_payload() {
        let photo = fixture(PHOTO_FIXTURE);
        let photos = collect_photos(&photo);
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0], "https://pbs.twimg.com/media/HXVvi--WQAALdVX.jpg");

        assert!(collect_photos(&fixture(TEXT_FIXTURE)).is_empty());
        // La fixture vidéo n'a qu'une entrée `mediaDetails` de type vidéo et
        // un tableau `photos` vide.
        assert!(collect_photos(&fixture(VIDEO_FIXTURE)).is_empty());

        // Deux photos construites depuis la fixture photo, doublon compris.
        let mut two = photo;
        let first = two["mediaDetails"][0].clone();
        let mut second = first.clone();
        second["media_url_https"] = Value::String("https://pbs.twimg.com/media/second.jpg".into());
        let details = two["mediaDetails"].as_array_mut().unwrap();
        details.push(second);
        details.push(first);
        let photos = collect_photos(&two);
        assert_eq!(photos.len(), 2);
        assert_eq!(photos[1], "https://pbs.twimg.com/media/second.jpg");
    }

    #[test]
    fn caps_photo_collection_at_four() {
        let mut payload = serde_json::json!({"mediaDetails": []});
        let details = payload["mediaDetails"].as_array_mut().unwrap();
        for index in 0..6 {
            details.push(serde_json::json!({
                "type": "photo",
                "media_url_https": format!("https://pbs.twimg.com/media/{index}.jpg")
            }));
        }
        assert_eq!(collect_photos(&payload).len(), MAX_TWEET_PHOTOS);
    }

    #[test]
    fn falls_back_to_the_photos_array() {
        let payload = serde_json::json!({
            "mediaDetails": [{"type": "video"}],
            "photos": [
                {"url": "https://pbs.twimg.com/media/a.jpg"},
                {"url": "http://pbs.twimg.com/media/b.jpg"}
            ]
        });
        assert_eq!(
            collect_photos(&payload),
            vec!["https://pbs.twimg.com/media/a.jpg".to_string()]
        );
    }

    #[test]
    fn decides_the_media_kind_from_the_payload() {
        assert_eq!(tweet_media_kind(true), MediaKind::Video);
        // Les photos deviennent des cartes : seul le tweet parent porte une
        // vidéo qui change le type du média.
        assert_eq!(tweet_media_kind(false), MediaKind::Image);
    }

    #[test]
    fn builds_original_photo_urls() {
        assert_eq!(
            photo_original_url("https://pbs.twimg.com/media/HXVvi--WQAALdVX.jpg"),
            "https://pbs.twimg.com/media/HXVvi--WQAALdVX.jpg?format=jpg&name=orig"
        );
        assert_eq!(
            photo_original_url("https://pbs.twimg.com/media/x.png?tag=1"),
            "https://pbs.twimg.com/media/x.png?format=png&name=orig"
        );
        // Une URL déjà paramétrée est réécrite proprement.
        assert_eq!(
            photo_original_url("https://pbs.twimg.com/media/x.jpeg?name=small"),
            "https://pbs.twimg.com/media/x.jpeg?format=jpg&name=orig"
        );
        // Hors pbs.twimg.com : inchangée.
        assert_eq!(
            photo_original_url("https://example.com/photo.jpg"),
            "https://example.com/photo.jpg"
        );
        assert_eq!(photo_original_url("pas une url"), "pas une url");
    }

    #[test]
    fn extracts_the_card_author_and_date() {
        let text = fixture(TEXT_FIXTURE);
        assert_eq!(extract_author_name(&text).as_deref(), Some("jack"));
        assert_eq!(extract_author_handle(&text).as_deref(), Some("jack"));
        assert_eq!(
            extract_created_at(&text).as_deref(),
            Some("2006-03-21T20:50:14.000Z")
        );
        assert_eq!(
            extract_avatar_url(&text).as_deref(),
            Some("https://pbs.twimg.com/profile_images/1661201415899951105/azNjKOSH_400x400.jpg")
        );
        let content = tweet_card_content(&text);
        assert_eq!(content.author_name, "jack");
        assert_eq!(content.author_handle, "jack");
        assert_eq!(content.text, "just setting up my twttr");
        assert_eq!(
            content.created_at.as_deref(),
            Some("2006-03-21T20:50:14.000Z")
        );
        assert_eq!(content.avatar, None);
    }

    #[test]
    fn keeps_the_syndication_payload_for_the_download() {
        let mut media = TweetMedia::default();
        absorb_syndication_payload(&mut media, fixture(TEXT_FIXTURE));
        assert_eq!(media.author_name.as_deref(), Some("jack"));
        assert_eq!(media.text.as_deref(), Some("just setting up my twttr"));
        let payload = media.payload.expect("payload de syndication conservé");
        assert_eq!(
            payload.get("user").and_then(|user| user.get("screen_name")),
            Some(&Value::String("jack".to_string()))
        );
        assert!(media.video_variants.is_empty());
    }

    #[test]
    fn prefers_the_note_tweet_text() {
        let payload = serde_json::json!({
            "text": "Début…",
            "note_tweet": {"text": "Texte long complet"}
        });
        assert_eq!(
            extract_full_tweet_text(&payload).as_deref(),
            Some("Texte long complet")
        );
        assert_eq!(
            extract_full_tweet_text(&serde_json::json!({"text": "court"})).as_deref(),
            Some("court")
        );
        assert_eq!(extract_full_tweet_text(&serde_json::json!({})), None);
    }

    #[test]
    fn strips_the_media_link_from_the_tweet_text() {
        let quote = fixture(QUOTE_FIXTURE);
        let quoted = quote.get("quoted_tweet").unwrap();
        assert_eq!(
            extract_full_tweet_text(quoted).as_deref(),
            Some("Allez wAllah")
        );
        // Sans `display_text_range`, le texte reste intact.
        assert_eq!(
            extract_full_tweet_text(&serde_json::json!({"text": "bonjour tout le monde"}))
                .as_deref(),
            Some("bonjour tout le monde")
        );
        // Un lien externe (hors média) n'est pas retiré.
        let payload = serde_json::json!({
            "text": "regarde ça https://example.com/article",
            "display_text_range": [0, 38]
        });
        assert_eq!(
            extract_full_tweet_text(&payload).as_deref(),
            Some("regarde ça https://example.com/article")
        );
    }

    #[test]
    fn extracts_the_quoted_tweet() {
        let quote = fixture(QUOTE_FIXTURE);
        let content = tweet_card_content(&quote);
        let quoted = content.quoted.as_ref().unwrap();
        assert_eq!(quoted.author_name, "berkani");
        assert_eq!(quoted.author_handle, "inconnu95267");
        assert_eq!(quoted.text, "Allez wAllah");
        // Le tweet parent n'a aucun média : sa carte doit citer les photos du
        // tweet cité, les deux.
        assert!(collect_photos(&quote).is_empty());
        assert_eq!(
            quoted
                .images
                .iter()
                .map(|image| image.source_url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://pbs.twimg.com/media/HXUsq5hWEAA20_W.jpg",
                "https://pbs.twimg.com/media/HXUsq5iWMAAasFj.jpg",
            ]
        );
        // Les octets sont téléchargés plus tard, au téléchargement du média.
        assert!(quoted.images.iter().all(|image| image.data.is_none()));
        // X suggère plusieurs recadrages par photo : la carte en choisit un
        // pour ne pas couper le sujet. Les coordonnées sont relatives à
        // l'image source.
        let (width, height) = (1152.0_f32, 2048.0_f32);
        assert_eq!(
            quoted.images[0].focus,
            vec![
                QuoteImageFocus {
                    x: 0.0,
                    y: 958.0 / height,
                    width: 1.0,
                    height: 645.0 / height,
                },
                QuoteImageFocus {
                    x: 0.0,
                    y: 704.0 / height,
                    width: 1.0,
                    height: 1152.0 / height,
                },
                QuoteImageFocus {
                    x: 0.0,
                    y: 624.0 / height,
                    width: 1.0,
                    height: 1313.0 / height,
                },
                QuoteImageFocus {
                    x: 51.0 / width,
                    y: 0.0,
                    width: 1024.0 / width,
                    height: 1.0,
                },
                QuoteImageFocus {
                    x: 0.0,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                },
            ]
        );
        assert_eq!(quoted.images[1].focus.len(), 5);
    }

    #[test]
    fn extracts_the_reply_parent() {
        let content = tweet_card_content(&fixture(REPLY_FIXTURE));
        let parent = content.reply_parent.as_ref().unwrap();
        assert_eq!(parent.author_name, "Tate News");
        assert_eq!(parent.author_handle, "TateNews_");
        // Le lien `t.co` qui pointe vers la photo est coupé, comme pour un
        // tweet : le bloc montre le texte, pas l'URL du média.
        assert_eq!(parent.text, "I don’t sleep with vaccinated women");
        assert_eq!(
            parent.created_at.as_deref(),
            Some("2024-01-07T14:15:03.000Z")
        );
        assert_eq!(parent.images.len(), 1);
        assert_eq!(
            parent.images[0].source_url,
            "https://pbs.twimg.com/media/GDPuebrXwAA80zX.jpg"
        );
        assert_eq!(parent.images[0].focus.len(), 5);
        // Pas de zone vidéo dans le bloc du parent : une vidéo y serait un
        // poster, comme une photo.
        assert!(parent.video.is_none());
        // La réponse elle-même n'a aucun média, ni citation.
        assert!(content.photos.is_empty());
        assert!(content.video.is_none());
        assert!(content.quoted.is_none());
    }

    #[test]
    fn extracts_the_reply_parent_without_media() {
        let content = tweet_card_content(&fixture(REPLY_TEXT_FIXTURE));
        let parent = content.reply_parent.as_ref().unwrap();
        assert_eq!(parent.author_name, "Tal Oran");
        assert_eq!(parent.author_handle, "travelingclatt");
        assert_eq!(
            parent.text,
            "Name a Palestinian invention.\nGenuinely, name one."
        );
        assert!(parent.images.is_empty());
        assert!(parent.video.is_none());
        assert!(content.photos.is_empty());
    }

    #[test]
    fn extracts_the_parent_of_a_self_reply() {
        let content = tweet_card_content(&fixture(REPLY_THREAD_FIXTURE));
        let parent = content.reply_parent.as_ref().unwrap();
        assert_eq!(parent.author_name, "Paul Graham");
        assert_eq!(parent.author_handle, "paulg");
        assert!(parent.text.starts_with("It's remarkable how many people"));
        assert!(parent.images.is_empty());
    }

    #[test]
    fn ignores_a_payload_without_reply_parent() {
        assert!(tweet_card_content(&fixture(TEXT_FIXTURE))
            .reply_parent
            .is_none());
        assert!(tweet_card_content(&fixture(QUOTE_FIXTURE))
            .reply_parent
            .is_none());
        assert!(tweet_card_content(&fixture(VIDEO_FIXTURE))
            .reply_parent
            .is_none());
    }

    #[test]
    fn ignores_an_empty_reply_parent() {
        for payload in [
            serde_json::json!({"parent": {}}),
            serde_json::json!({"parent": null}),
            serde_json::json!({"parent": "pas un objet"}),
            // Parent réduit à son identifiant : rien à afficher.
            serde_json::json!({"parent": {"id_str": "42"}}),
        ] {
            assert_eq!(reply_parent_content(&payload), None);
        }
    }

    #[test]
    fn keeps_the_reply_parent_apart_from_the_quoted_tweet() {
        let mut reply = fixture(REPLY_FIXTURE);
        // Le parent cite lui-même un tweet : ce nid n'est pas remonté.
        reply["parent"]["quoted_tweet"] = serde_json::json!({
            "id_str": "42",
            "text": "citation imbriquée",
            "user": {"name": "Citation", "screen_name": "quote"},
            "mediaDetails": [{
                "type": "photo",
                "media_url_https": "https://pbs.twimg.com/media/nested.jpg"
            }]
        });
        let content = tweet_card_content(&reply);
        assert!(content.quoted.is_none());
        let parent = content.reply_parent.as_ref().unwrap();
        assert_eq!(parent.text, "I don’t sleep with vaccinated women");
        assert_eq!(parent.images.len(), 1);
        assert_eq!(
            parent.images[0].source_url,
            "https://pbs.twimg.com/media/GDPuebrXwAA80zX.jpg"
        );

        // Une réponse qui cite aussi un tweet garde les deux blocs, chacun son
        // contenu.
        reply["quoted_tweet"] = fixture(QUOTE_FIXTURE)["quoted_tweet"].clone();
        let content = tweet_card_content(&reply);
        assert!(content.reply_parent.is_some());
        let quoted = content.quoted.as_ref().unwrap();
        assert_eq!(quoted.author_handle, "inconnu95267");
        assert_eq!(quoted.text, "Allez wAllah");
        assert_eq!(quoted.images.len(), 2);
    }

    #[test]
    fn falls_back_to_the_parent_video_poster() {
        let video = fixture(VIDEO_FIXTURE);
        let payload = serde_json::json!({
            "parent": {
                "id_str": "42",
                "text": "Une vidéo",
                "created_at": "2022-10-26T23:11:33.000Z",
                "user": {"name": "Elon Musk", "screen_name": "elonmusk"},
                "mediaDetails": video["mediaDetails"].clone(),
            }
        });
        let parent = reply_parent_content(&payload).unwrap();
        assert!(parent.video.is_none());
        assert_eq!(
            parent
                .images
                .iter()
                .map(|image| image.source_url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://pbs.twimg.com/ext_tw_video_thumb/1585341912877146112/pu/img/DwJ7wlGIe9iryk6N.jpg"
            ]
        );
    }

    #[test]
    fn empties_the_text_of_a_media_only_tweet() {
        // `display_text_range: [0, 0]` : le texte n'est que le lien vers le
        // média. X n'affiche rien, la carte non plus.
        let media_only = serde_json::json!({
            "text": "https://t.co/Q9OjlJhi7f",
            "display_text_range": [0, 0]
        });
        assert_eq!(extract_full_tweet_text(&media_only), None);

        let payload = serde_json::json!({
            "parent": {
                "id_str": "42",
                "text": "https://t.co/pic",
                "display_text_range": [0, 0],
                "user": {"name": "Someone", "screen_name": "someone"},
                "mediaDetails": [{
                    "type": "photo",
                    "media_url_https": "https://pbs.twimg.com/media/pic.jpg"
                }]
            }
        });
        let parent = reply_parent_content(&payload).unwrap();
        assert!(parent.text.is_empty());
        assert_eq!(parent.images.len(), 1);

        // Un tweet avec du texte et un média garde son texte, sans le lien.
        let with_text = serde_json::json!({
            "text": "Photo https://t.co/abc",
            "display_text_range": [0, 6]
        });
        assert_eq!(
            extract_full_tweet_text(&with_text).as_deref(),
            Some("Photo")
        );
    }

    #[test]
    fn ignores_media_outside_the_quoted_tweet() {
        let payload = serde_json::json!({
            "mediaDetails": [{
                "type": "photo",
                "media_url_https": "https://pbs.twimg.com/media/parent.jpg"
            }],
            "quoted_tweet": {
                "text": "Sans média",
                "user": {"name": "berkani", "screen_name": "inconnu95267"}
            }
        });
        let quoted = quoted_tweet_content(&payload).unwrap();
        assert!(quoted.images.is_empty());
    }

    #[test]
    fn skips_the_quoted_video_when_photos_follow() {
        // Une vidéo citée n'est pas une photo : seules les photos du payload
        // alimentent le bloc de citation.
        let payload = serde_json::json!({
            "quoted_tweet": {
                "text": "Deux médias",
                "user": {"name": "berkani", "screen_name": "inconnu95267"},
                "mediaDetails": [
                    {
                        "type": "video",
                        "media_url_https": "https://pbs.twimg.com/amplify_video_thumb/1/img/x.jpg"
                    },
                    {
                        "type": "photo",
                        "media_url_https": "https://pbs.twimg.com/media/photo.jpg",
                        "original_info": {
                            "width": 200,
                            "height": 100,
                            "focus_rects": [{"x": 50, "y": 0, "w": 100, "h": 100}]
                        }
                    }
                ]
            }
        });
        let images = quoted_tweet_images(&payload);
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].source_url,
            "https://pbs.twimg.com/media/photo.jpg"
        );
        assert_eq!(images[0].focus.len(), 1);
        assert_eq!(images[0].focus[0].x, 0.25);
    }

    #[test]
    fn caps_quoted_photos_at_four() {
        let media: Vec<serde_json::Value> = (0..6)
            .map(|index| {
                serde_json::json!({
                    "type": "photo",
                    "media_url_https": format!("https://pbs.twimg.com/media/photo{index}.jpg")
                })
            })
            .collect();
        let payload = serde_json::json!({
            "quoted_tweet": {
                "text": "Beaucoup de photos",
                "user": {"name": "berkani", "screen_name": "inconnu95267"},
                "mediaDetails": media
            }
        });
        assert_eq!(quoted_tweet_images(&payload).len(), MAX_TWEET_PHOTOS);
    }

    #[test]
    fn ignores_a_payload_without_quoted_tweet() {
        let text = fixture(TEXT_FIXTURE);
        assert!(quoted_tweet_content(&text).is_none());
        assert!(quoted_tweet_images(&text).is_empty());
        assert!(tweet_card_content(&text).quoted.is_none());
    }

    #[test]
    fn falls_back_to_the_quoted_video_poster() {
        let payload = serde_json::json!({
            "quoted_tweet": {
                "text": "Regarde ça",
                "user": {"name": "berkani", "screen_name": "inconnu95267"},
                "mediaDetails": [{
                    "type": "video",
                    "media_url_https": "https://pbs.twimg.com/amplify_video_thumb/1/img/x.jpg"
                }]
            }
        });
        let quoted = quoted_tweet_content(&payload).unwrap();
        assert_eq!(quoted.text, "Regarde ça");
        assert_eq!(quoted.images.len(), 1);
        assert_eq!(
            quoted.images[0].source_url,
            "https://pbs.twimg.com/amplify_video_thumb/1/img/x.jpg"
        );
        assert!(quoted.images[0].data.is_none());
    }

    #[test]
    fn ignores_an_empty_quoted_tweet() {
        let payload = serde_json::json!({"quoted_tweet": {"id_str": "42"}});
        assert!(quoted_tweet_content(&payload).is_none());
    }

    #[test]
    fn extracts_the_tweet_photos() {
        let photo = fixture(PHOTO_FIXTURE);
        let photos = tweet_photos(&photo);
        assert_eq!(photos.len(), 1);
        assert_eq!(
            photos[0].source_url,
            "https://pbs.twimg.com/media/HXVvi--WQAALdVX.jpg"
        );
        assert!(photos[0].data.is_none());
        // X suggère plusieurs recadrages pour la photo du tweet parent aussi.
        assert_eq!(photos[0].focus.len(), 5);
        let content = tweet_card_content(&photo);
        assert_eq!(content.photos.len(), 1);
        assert!(content.video.is_none());
    }

    #[test]
    fn extracts_the_tweet_video() {
        let video = fixture(VIDEO_FIXTURE);
        let variants = tweet_video_variants(&video);
        assert!(!variants.is_empty());
        assert!(variants.iter().any(|variant| variant
            .url
            .ends_with("1920x1080/aeoVUvTgj4wHShhN.mp4?tag=14")));
        assert_eq!(tweet_video_aspect(&video), Some(16.0 / 9.0));
        // Une vidéo n'alimente pas la grille de photos.
        assert!(tweet_photos(&video).is_empty());
        let content = tweet_card_content(&video);
        assert!(content.photos.is_empty());
        assert_eq!(content.video, Some(TweetVideo { aspect: 16.0 / 9.0 }));
    }

    #[test]
    fn extracts_the_quoted_tweet_video() {
        let payload = serde_json::json!({
            "quoted_tweet": {
                "text": "Regarde ça",
                "user": {"name": "berkani", "screen_name": "inconnu95267"},
                "mediaDetails": [{
                    "type": "video",
                    "media_url_https": "https://pbs.twimg.com/amplify_video_thumb/1/img/x.jpg",
                    "video_info": {
                        "aspect_ratio": [9, 16],
                        "variants": [{
                            "content_type": "video/mp4",
                            "bitrate": 832000,
                            "url": "https://video.twimg.com/quoted.mp4"
                        }]
                    }
                }]
            }
        });
        assert_eq!(quoted_tweet_video_aspect(&payload), Some(9.0 / 16.0));
        let variants = quoted_tweet_video_variants(&payload);
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].url, "https://video.twimg.com/quoted.mp4");
        let quoted = quoted_tweet_content(&payload).unwrap();
        assert_eq!(quoted.video, Some(TweetVideo { aspect: 9.0 / 16.0 }));
        // La vidéo citée remplace le poster : pas de photo fixe en dessous.
        assert!(quoted.images.is_empty());
    }

    #[test]
    fn keeps_the_parent_and_quoted_videos_apart() {
        let payload = serde_json::json!({
            "mediaDetails": [{
                "type": "video",
                "media_url_https": "https://pbs.twimg.com/parent.jpg",
                "video_info": {
                    "aspect_ratio": [16, 9],
                    "variants": [{
                        "content_type": "video/mp4",
                        "url": "https://video.twimg.com/parent.mp4"
                    }]
                }
            }],
            "quoted_tweet": {
                "text": "Regarde ça",
                "user": {"name": "berkani", "screen_name": "inconnu95267"},
                "mediaDetails": [{
                    "type": "video",
                    "media_url_https": "https://pbs.twimg.com/quoted.jpg",
                    "video_info": {
                        "aspect_ratio": [9, 16],
                        "variants": [{
                            "content_type": "video/mp4",
                            "url": "https://video.twimg.com/quoted.mp4"
                        }]
                    }
                }]
            }
        });
        let parent = tweet_video_variants(&payload);
        assert_eq!(parent.len(), 1);
        assert_eq!(parent[0].url, "https://video.twimg.com/parent.mp4");
        let quoted = quoted_tweet_video_variants(&payload);
        assert_eq!(quoted.len(), 1);
        assert_eq!(quoted[0].url, "https://video.twimg.com/quoted.mp4");
        assert_eq!(tweet_video_aspect(&payload), Some(16.0 / 9.0));
        assert_eq!(quoted_tweet_video_aspect(&payload), Some(9.0 / 16.0));
    }
}
