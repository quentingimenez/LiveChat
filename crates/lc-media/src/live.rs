//! Live streams: TikTok, YouTube and Twitch.
//!
//! A live has no file and no known length. The server never downloads it:
//!
//! 1. [`live_page`] recognises the link of a live page (Twitch channel,
//!    TikTok `/@user/live`, YouTube `/@handle/live`…) without any network
//!    access. A YouTube video link (`watch?v=`) is only known to be live once
//!    yt-dlp reads it: the download then stops on [`LIVE_MATCH_FILTER`] and
//!    reports [`MediaErrorCode::LiveStream`].
//! 2. [`probe_live`] asks yt-dlp whether the live is running and which stream
//!    URLs to read ([`LiveProbe`]).
//! 3. [`relay_args`] builds the ffmpeg command that copies those streams into
//!    a fragmented MP4 on its standard output, which [`Mp4FragmentSplitter`]
//!    cuts into an init segment and self-contained fragments: a player that
//!    joins late gets the init segment then the next fragment, which starts
//!    on a key frame.
//!
//! Nothing here is re-encoded: the relay copies the platform's H.264/AAC.

use std::time::Duration;

use serde::Deserialize;
use url::Url;

use crate::config::MediaConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};

/// Platform of a live stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LivePlatform {
    /// YouTube live (`/@handle/live`, or a `watch?v=` video that is live).
    YouTube,
    /// Twitch channel.
    Twitch,
    /// TikTok LIVE (`/@user/live`).
    TikTok,
}

/// A recognised live page, with the canonical URL that identifies it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LivePage {
    /// Platform hosting the live.
    pub platform: LivePlatform,
    /// Canonical URL (cache key and yt-dlp input).
    pub canonical_url: String,
}

/// yt-dlp `--match-filter` added to every download: a source that turns out
/// to be live is skipped instead of being recorded until the timeout.
pub const LIVE_MATCH_FILTER: &str = "!is_live";

/// yt-dlp `--print` added to every download, before the match filter runs:
/// `--print` makes yt-dlp quiet, so the line saying that
/// [`LIVE_MATCH_FILTER`] skipped a source is never written, and the skip
/// exits with code 0 and no file. The line starts with `[`, so the title
/// parser ignores it.
pub const LIVE_STATUS_PRINT: &str = "pre_process:[lc-media] live_status=%(live_status)s";

/// Line [`LIVE_STATUS_PRINT`] writes for a running live.
const LIVE_STATUS_LIVE_LINE: &str = "[lc-media] live_status=is_live";

/// Highest picture relayed to the overlays. Every overlay reads its own copy
/// of the relay, so the height bounds the server's upload per overlay.
pub const LIVE_MAX_HEIGHT: u32 = 720;

/// Longest wait for the probe of a live.
pub const LIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(45);

/// Largest MP4 box accepted from the relay (a fragment holds a couple of
/// seconds of video): anything bigger is a broken stream, not a fragment.
pub const MAX_RELAY_BOX_BYTES: u64 = 64 * 1024 * 1024;

/// First path segments of `twitch.tv` that are site pages, not channels.
const TWITCH_RESERVED_PATHS: &[&str] = &[
    "bits",
    "broadcast",
    "collections",
    "creatorcamp",
    "directory",
    "downloads",
    "drops",
    "embed",
    "event",
    "friends",
    "following",
    "inventory",
    "jobs",
    "login",
    "messages",
    "moderator",
    "p",
    "popout",
    "prime",
    "privacy",
    "products",
    "search",
    "settings",
    "signup",
    "store",
    "subscriptions",
    "team",
    "turbo",
    "videos",
    "wallet",
];

/// Hosts of the three platforms' live pages.
const YOUTUBE_LIVE_HOSTS: &[&str] = &["youtube.com", "www.youtube.com", "m.youtube.com"];
const TWITCH_LIVE_HOSTS: &[&str] = &["twitch.tv", "www.twitch.tv", "m.twitch.tv"];
const TIKTOK_LIVE_HOSTS: &[&str] = &["tiktok.com", "www.tiktok.com", "m.tiktok.com"];

/// Recognises the link of a live page, without any network access.
///
/// * Twitch: `twitch.tv/<channel>` (a clip, a video or a site page is not);
/// * TikTok: `tiktok.com/@<user>/live`;
/// * YouTube: `youtube.com/@<handle>/live`, `/channel/<id>/live`,
///   `/c/<name>/live`, `/user/<name>/live`.
///
/// Query and fragment are dropped from the canonical URL; Twitch and TikTok
/// names are lowercased (both platforms ignore their case).
pub fn live_page(raw: &str) -> Option<LivePage> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    if TWITCH_LIVE_HOSTS.contains(&host.as_str()) {
        let [channel] = segments.as_slice() else {
            return None;
        };
        let channel = channel.to_ascii_lowercase();
        if !is_twitch_channel_name(&channel) || TWITCH_RESERVED_PATHS.contains(&channel.as_str()) {
            return None;
        }
        return Some(LivePage {
            platform: LivePlatform::Twitch,
            canonical_url: format!("https://www.twitch.tv/{channel}"),
        });
    }
    if TIKTOK_LIVE_HOSTS.contains(&host.as_str()) {
        let [user, "live"] = segments.as_slice() else {
            return None;
        };
        let user = user.strip_prefix('@')?.to_ascii_lowercase();
        if !is_tiktok_user_name(&user) {
            return None;
        }
        return Some(LivePage {
            platform: LivePlatform::TikTok,
            canonical_url: format!("https://www.tiktok.com/@{user}/live"),
        });
    }
    if YOUTUBE_LIVE_HOSTS.contains(&host.as_str()) {
        let path = match segments.as_slice() {
            [handle, "live"] if handle.len() > 1 && handle.starts_with('@') => {
                format!("{handle}/live")
            }
            [prefix @ ("channel" | "c" | "user"), name, "live"] => {
                format!("{prefix}/{name}/live")
            }
            _ => return None,
        };
        if !path.chars().all(is_url_path_char) {
            return None;
        }
        return Some(LivePage {
            platform: LivePlatform::YouTube,
            canonical_url: format!("https://www.youtube.com/{path}"),
        });
    }
    None
}

/// Platform that may host a live at this URL (live page or not).
pub fn live_platform(raw: &str) -> Option<LivePlatform> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" || host == "youtube.com" || host.ends_with(".youtube.com") {
        Some(LivePlatform::YouTube)
    } else if host == "twitch.tv" || host.ends_with(".twitch.tv") {
        Some(LivePlatform::Twitch)
    } else if host == "tiktok.com" || host.ends_with(".tiktok.com") {
        Some(LivePlatform::TikTok)
    } else {
        None
    }
}

/// Twitch login: 3 to 25 ASCII letters, digits or `_`.
fn is_twitch_channel_name(name: &str) -> bool {
    (3..=25).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// TikTok username: letters, digits, `_` and `.`, at most 24.
fn is_tiktok_user_name(name: &str) -> bool {
    (1..=24).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.')
}

/// Characters kept from a YouTube handle or channel path (already decoded
/// percent-encoding stays encoded: `%` is accepted).
fn is_url_path_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '@' | '/' | '_' | '-' | '.' | '%')
}

/// `true` when a yt-dlp download skipped its source because it is live
/// ([`LIVE_STATUS_PRINT`], [`LIVE_MATCH_FILTER`]).
pub fn ytdlp_skipped_live(stdout: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.trim() == LIVE_STATUS_LIVE_LINE)
}

/// What the platform said about a live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveProbe {
    /// The live is running.
    Online(LiveStream),
    /// The live is over, has not started, or the streamer is offline.
    Offline,
}

/// A running live, as yt-dlp described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveStream {
    /// Title of the live (without the date yt-dlp appends).
    pub title: Option<String>,
    /// Channel or streamer name.
    pub channel: Option<String>,
    /// Preview picture of the live, if any.
    pub thumbnail_url: Option<String>,
    /// Picture size of the relayed stream, if known.
    pub width: Option<u32>,
    /// Picture height of the relayed stream, if known.
    pub height: Option<u32>,
    /// Streams to read: one muxed stream, or a video then an audio stream.
    pub inputs: Vec<LiveInput>,
}

/// One stream read by the relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveInput {
    /// `http`/`https` URL of the stream (HLS playlist, FLV…).
    pub url: String,
    /// HTTP headers the platform expects (`User-Agent`, `Referer`…).
    pub headers: Vec<(String, String)>,
}

/// yt-dlp format selector of a live: a muxed H.264 stream first (Twitch,
/// TikTok), else H.264 video plus AAC audio (YouTube), else whatever is best,
/// never taller than `max_height`.
pub fn live_format_selector(max_height: u32) -> String {
    let height = max_height.clamp(144, LIVE_MAX_HEIGHT);
    format!(
        "b[height<=?{height}][vcodec^=?avc1]\
         /bv*[height<=?{height}][vcodec^=?avc1]+ba[acodec^=?mp4a]\
         /b[height<=?{height}]\
         /bv*[height<=?{height}]+ba\
         /b"
    )
}

/// yt-dlp arguments of a live probe (cookies are added by the caller).
///
/// TikTok refuses its HLS playlist outside its own player (403, yt-dlp's
/// download included) but serves the same live as FLV over HTTPS: a TikTok
/// live takes that direct stream first. Its height is not known to yt-dlp,
/// so it is not capped.
pub fn probe_args(config: &MediaConfig, url: &str) -> Vec<String> {
    let mut format = live_format_selector(config.video.max_height);
    if live_platform(url) == Some(LivePlatform::TikTok) {
        format = format!("b[protocol=https]/{format}");
    }
    vec![
        "--ignore-config".to_string(),
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
        "--skip-download".to_string(),
        "--dump-single-json".to_string(),
        "--format".to_string(),
        format,
        // Option terminator: the URL can never be read as an option.
        "--".to_string(),
        url.to_string(),
    ]
}

/// Probes a live: is it running, and which streams to relay.
///
/// An error message that says the live is not running (offline channel,
/// upcoming or finished event) is an [`LiveProbe::Offline`], not an error.
pub async fn probe_live(config: &MediaConfig, url: &str) -> MediaResult<LiveProbe> {
    let temp_dir = tempfile::tempdir().map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "dossier temporaire de la sonde du direct",
            &error,
        )
    })?;
    let mut args = probe_args(config, url);
    if let Some((cookie, domain)) = live_cookie(config, url) {
        let cookie_path = crate::download::write_cookie_file(temp_dir.path(), cookie, domain)?;
        insert_cookies(&mut args, &cookie_path.display().to_string());
    }
    let timeout = config.download.timeout.min(LIVE_PROBE_TIMEOUT);
    match crate::process::run_command(
        &config.tools.ytdlp,
        &args,
        timeout,
        MediaErrorCode::DownloadFailed,
    )
    .await
    {
        Ok(output) => parse_probe(&output.stdout),
        Err(error) if says_offline(error.raw_message().unwrap_or(error.message())) => {
            Ok(LiveProbe::Offline)
        }
        Err(error) => Err(error),
    }
}

/// Cookie configured for the live's platform (TikTok and YouTube lives may
/// need one; Twitch never does).
/// Adds `--cookies <path>` to probe arguments, before the `-- <url>` that
/// must stay last.
fn insert_cookies(args: &mut Vec<String>, cookie_path: &str) {
    let insert_at = args.len().saturating_sub(2);
    args.insert(insert_at, cookie_path.to_string());
    args.insert(insert_at, "--cookies".to_string());
}

fn live_cookie<'a>(config: &'a MediaConfig, url: &str) -> Option<(&'a str, &'static str)> {
    match live_platform(url)? {
        LivePlatform::TikTok => config
            .tools
            .tiktok_cookie
            .as_deref()
            .filter(|cookie| !cookie.trim().is_empty())
            .map(|cookie| (cookie, ".tiktok.com")),
        LivePlatform::YouTube => config
            .tools
            .youtube_cookie
            .as_deref()
            .filter(|cookie| !cookie.trim().is_empty())
            .map(|cookie| (cookie, ".youtube.com")),
        LivePlatform::Twitch => None,
    }
}

/// `true` when a yt-dlp message says the live is not running.
pub fn says_offline(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    [
        "not currently live",
        "is offline",
        "this live event will begin",
        "live event will begin",
        "premieres in",
        "this live event has ended",
        "live stream recording is not available",
        "has not started yet",
        "stream is offline",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
}

/// JSON fields read from `yt-dlp --dump-single-json`.
#[derive(Debug, Default, Deserialize)]
struct ProbeJson {
    live_status: Option<String>,
    is_live: Option<bool>,
    title: Option<String>,
    fulltitle: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    thumbnail: Option<String>,
    url: Option<String>,
    #[serde(default)]
    http_headers: std::collections::BTreeMap<String, String>,
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    requested_formats: Vec<FormatJson>,
}

/// One requested format of a merged selection.
#[derive(Debug, Default, Deserialize)]
struct FormatJson {
    url: Option<String>,
    #[serde(default)]
    http_headers: std::collections::BTreeMap<String, String>,
    width: Option<u32>,
    height: Option<u32>,
}

/// Reads the probe output of a live.
///
/// `live_status` decides (`is_live` only when it is absent): any other status
/// (`was_live`, `is_upcoming`, `post_live`, `not_live`) is offline. A running
/// live must name at least one `http(s)` stream, else the probe is an error.
pub fn parse_probe(stdout: &str) -> MediaResult<LiveProbe> {
    let json: ProbeJson = serde_json::from_str(stdout.trim()).map_err(|error| {
        MediaError::new(
            MediaErrorCode::DownloadFailed,
            format!("réponse de la sonde du direct illisible : {error}"),
        )
    })?;
    let live = match json.live_status.as_deref() {
        Some(status) => status == "is_live",
        None => json.is_live == Some(true),
    };
    if !live {
        return Ok(LiveProbe::Offline);
    }
    let mut inputs = Vec::new();
    let (mut width, mut height) = (json.width, json.height);
    if json.requested_formats.is_empty() {
        if let Some(url) = json.url.as_deref() {
            inputs.push(live_input(url, &json.http_headers)?);
        }
    } else {
        for format in &json.requested_formats {
            let Some(url) = format.url.as_deref() else {
                continue;
            };
            inputs.push(live_input(url, &format.http_headers)?);
            if format.height.is_some() {
                width = width.or(format.width);
                height = height.or(format.height);
            }
        }
    }
    if inputs.is_empty() || inputs.len() > 2 {
        return Err(MediaError::new(
            MediaErrorCode::DownloadFailed,
            format!(
                "la sonde du direct n'a pas donné de flux lisible ({} flux)",
                inputs.len()
            ),
        ));
    }
    let title = json
        .fulltitle
        .or(json.title)
        .map(|title| strip_live_date(title.trim()).to_string())
        .filter(|title| !title.is_empty());
    let channel = json
        .channel
        .or(json.uploader)
        .map(|channel| channel.trim().to_string())
        .filter(|channel| !channel.is_empty());
    let thumbnail_url = json.thumbnail.filter(|thumbnail| is_http_url(thumbnail));
    Ok(LiveProbe::Online(LiveStream {
        title,
        channel,
        thumbnail_url,
        width,
        height,
        inputs,
    }))
}

/// Builds a relay input; refuses anything but an `http(s)` URL and drops a
/// header that could break the `-headers` block (CR/LF).
fn live_input(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
) -> MediaResult<LiveInput> {
    if !is_http_url(url) {
        return Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "flux du direct refusé : seule une URL http(s) est relayée",
        ));
    }
    let headers = headers
        .iter()
        .filter(|(name, value)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !value.contains(['\r', '\n'])
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok(LiveInput {
        url: url.to_string(),
        headers,
    })
}

/// `true` for an absolute `http`/`https` URL.
fn is_http_url(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// yt-dlp appends the start date to the title of a running live
/// (`Title 2026-11-30 13:30`): the board shows the title alone.
fn strip_live_date(title: &str) -> &str {
    let bytes = title.as_bytes();
    // " YYYY-MM-DD HH:MM" is 17 bytes.
    if bytes.len() > 17 {
        let suffix = &bytes[bytes.len() - 17..];
        let pattern = b" 0000-00-00 00:00";
        let matches = suffix.iter().zip(pattern).all(|(byte, expected)| {
            if *expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == expected
            }
        });
        if matches {
            return title[..title.len() - 17].trim_end();
        }
    }
    title
}

/// ffmpeg arguments of the relay: copies the live's streams, without
/// re-encoding, into a fragmented MP4 written to standard output.
///
/// Every fragment starts on a key frame (`frag_keyframe`), so a player can
/// start from any fragment once it has the init segment (`empty_moov`).
/// `rw_timeout` ends the relay when the platform stops sending (15 s), and
/// only network protocols may be opened (an HLS playlist cannot name a local
/// file).
pub fn relay_args(inputs: &[LiveInput]) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
    ];
    for input in inputs {
        args.push("-rw_timeout".to_string());
        args.push("15000000".to_string());
        args.push("-protocol_whitelist".to_string());
        args.push("http,https,tcp,tls,crypto".to_string());
        if !input.headers.is_empty() {
            let block: String = input
                .headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect();
            args.push("-headers".to_string());
            args.push(block);
        }
        args.push("-i".to_string());
        args.push(input.url.clone());
    }
    if inputs.len() >= 2 {
        args.extend(["-map", "0:v:0", "-map", "1:a:0"].map(str::to_string));
    } else {
        args.extend(["-map", "0:v:0", "-map", "0:a:0?"].map(str::to_string));
    }
    args.extend(relay_output_args());
    args
}

/// ffmpeg arguments of a relay fed on its standard input with the MPEG-TS
/// segments of a live (a Twitch live without its ads, see
/// [`crate::twitch`]): the same copy into a fragmented MP4 as [`relay_args`].
pub fn relay_args_from_stdin() -> Vec<String> {
    let mut args: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "mpegts",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
    ]
    .map(str::to_string)
    .to_vec();
    args.extend(relay_output_args());
    args
}

/// Output half shared by the relays: copy into a fragmented MP4 on stdout.
fn relay_output_args() -> Vec<String> {
    [
        "-c",
        "copy",
        "-bsf:a",
        "aac_adtstoasc",
        "-f",
        "mp4",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof",
        "pipe:1",
    ]
    .map(str::to_string)
    .to_vec()
}

/// Piece of the relay's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mp4Chunk {
    /// Everything before the first fragment (`ftyp` + `moov`): sent first to
    /// every player.
    Init(Vec<u8>),
    /// One fragment (`moof` + `mdat`, with any box that precedes them).
    Fragment(Vec<u8>),
}

/// Cuts a fragmented MP4 byte stream into its init segment and fragments.
///
/// Bytes are pushed as they arrive; whole top-level boxes are kept until a
/// fragment is complete. A box larger than [`MAX_RELAY_BOX_BYTES`], a box
/// with a size smaller than its header, or one that runs to the end of the
/// file (size 0) is an error: the relay is broken and must stop.
#[derive(Debug, Default)]
pub struct Mp4FragmentSplitter {
    buffer: Vec<u8>,
    pending: Vec<u8>,
    init_sent: bool,
    fragment_open: bool,
}

impl Mp4FragmentSplitter {
    /// New splitter, before the init segment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds bytes and returns the chunks they complete, in order.
    pub fn push(&mut self, data: &[u8]) -> MediaResult<Vec<Mp4Chunk>> {
        self.buffer.extend_from_slice(data);
        let mut chunks = Vec::new();
        let mut offset = 0usize;
        while let Some((box_type, box_len)) = box_header(&self.buffer[offset..])? {
            let Some(end) = offset
                .checked_add(box_len)
                .filter(|end| *end <= self.buffer.len())
            else {
                break;
            };
            let bytes = &self.buffer[offset..end];
            match &box_type {
                b"moof" => {
                    if !self.init_sent {
                        chunks.push(Mp4Chunk::Init(std::mem::take(&mut self.pending)));
                        self.init_sent = true;
                    }
                    self.pending.extend_from_slice(bytes);
                    self.fragment_open = true;
                }
                b"mdat" if self.fragment_open => {
                    self.pending.extend_from_slice(bytes);
                    chunks.push(Mp4Chunk::Fragment(std::mem::take(&mut self.pending)));
                    self.fragment_open = false;
                }
                _ => self.pending.extend_from_slice(bytes),
            }
            offset = end;
        }
        self.buffer.drain(..offset);
        Ok(chunks)
    }
}

/// Type and total length of the box at the start of `bytes`, once its header
/// is complete.
fn box_header(bytes: &[u8]) -> MediaResult<Option<([u8; 4], usize)>> {
    if bytes.len() < 8 {
        return Ok(None);
    }
    let size = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let box_type = [bytes[4], bytes[5], bytes[6], bytes[7]];
    let (size, header_len) = if size == 1 {
        if bytes.len() < 16 {
            return Ok(None);
        }
        let mut large = [0u8; 8];
        large.copy_from_slice(&bytes[8..16]);
        (u64::from_be_bytes(large), 16)
    } else {
        (size, 8)
    };
    if size == 0 || size < header_len || size > MAX_RELAY_BOX_BYTES {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            format!(
                "flux du direct invalide : boîte {} de {size} octets",
                String::from_utf8_lossy(&box_type)
            ),
        ));
    }
    let size = usize::try_from(size).map_err(|_| {
        MediaError::new(
            MediaErrorCode::InvalidMedia,
            "flux du direct invalide : boîte trop grande",
        )
    })?;
    Ok(Some((box_type, size)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn page(raw: &str) -> Option<(LivePlatform, String)> {
        live_page(raw).map(|page| (page.platform, page.canonical_url))
    }

    #[test]
    fn recognises_the_live_pages_of_the_three_platforms() {
        assert_eq!(
            page("https://www.twitch.tv/LofiGirl?referrer=raid"),
            Some((
                LivePlatform::Twitch,
                "https://www.twitch.tv/lofigirl".to_string()
            ))
        );
        assert_eq!(
            page("https://m.twitch.tv/some_streamer/"),
            Some((
                LivePlatform::Twitch,
                "https://www.twitch.tv/some_streamer".to_string()
            ))
        );
        assert_eq!(
            page("https://www.tiktok.com/@Some.User/live?lang=fr#x"),
            Some((
                LivePlatform::TikTok,
                "https://www.tiktok.com/@some.user/live".to_string()
            ))
        );
        assert_eq!(
            page("https://youtube.com/@LofiGirl/live?si=abc"),
            Some((
                LivePlatform::YouTube,
                "https://www.youtube.com/@LofiGirl/live".to_string()
            ))
        );
        assert_eq!(
            page("https://www.youtube.com/channel/UCSJ4gkVC6NrvII8umztf0Ow/live"),
            Some((
                LivePlatform::YouTube,
                "https://www.youtube.com/channel/UCSJ4gkVC6NrvII8umztf0Ow/live".to_string()
            ))
        );
    }

    #[test]
    fn leaves_videos_clips_and_site_pages_to_the_media_pipeline() {
        for raw in [
            "https://www.twitch.tv/videos/123456789",
            "https://www.twitch.tv/lofigirl/clip/AbcDef",
            "https://clips.twitch.tv/AbcDef",
            "https://www.twitch.tv/directory",
            "https://www.twitch.tv/",
            "https://www.twitch.tv/ab",
            "https://www.tiktok.com/@user/video/7300000000000000000",
            "https://www.tiktok.com/@user",
            "https://www.tiktok.com/live",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://www.youtube.com/live/jNQXAC9IVRw",
            "https://youtu.be/jNQXAC9IVRw",
            "https://www.youtube.com/@LofiGirl",
            "https://www.youtube.com/@/live",
            "https://www.youtube.com/channel//live",
            "https://www.youtube.com/@bad!handle/live",
            "https://www.youtube.com/c/a+b/live",
            "https://www.tiktok.com/@bad!name/live",
            "https://www.tiktok.com/@abcdefghijklmnopqrstuvwxy/live",
            "https://example.test/@user/live",
            "ftp://www.twitch.tv/lofigirl",
            "not a url",
        ] {
            assert_eq!(live_page(raw), None, "{raw}");
        }
    }

    #[test]
    fn names_the_platform_of_any_link() {
        assert_eq!(
            live_platform("https://youtu.be/abc"),
            Some(LivePlatform::YouTube)
        );
        assert_eq!(
            live_platform("https://clips.twitch.tv/x"),
            Some(LivePlatform::Twitch)
        );
        assert_eq!(
            live_platform("https://vm.tiktok.com/x"),
            Some(LivePlatform::TikTok)
        );
        for raw in ["https://youtube.com/x", "https://www.youtube.com/x"] {
            assert_eq!(live_platform(raw), Some(LivePlatform::YouTube), "{raw}");
        }
        assert_eq!(
            live_platform("https://twitch.tv/x"),
            Some(LivePlatform::Twitch)
        );
        assert_eq!(
            live_platform("https://tiktok.com/@x/live"),
            Some(LivePlatform::TikTok)
        );
        assert_eq!(live_platform("https://kick.com/x"), None);
        assert_eq!(live_platform("https://nottwitch.tv/x"), None);
    }

    #[test]
    fn a_running_live_names_its_streams_and_headers() {
        let json = r#"{
            "live_status": "is_live", "is_live": true,
            "title": "lofi radio 2026-11-30 13:30", "fulltitle": "lofi radio",
            "channel": "Lofi Girl", "thumbnail": "https://i.ytimg.com/vi/x/hq.jpg",
            "requested_formats": [
                {"url": "https://manifest.example/video.m3u8", "width": 1280, "height": 720,
                 "http_headers": {"User-Agent": "UA", "Bad\nName": "x", "Referer": "a\r\nb"}},
                {"url": "https://manifest.example/audio.m3u8", "http_headers": {}}
            ]
        }"#;
        let LiveProbe::Online(stream) = parse_probe(json).unwrap() else {
            panic!("live attendu");
        };
        assert_eq!(stream.title.as_deref(), Some("lofi radio"));
        assert_eq!(stream.channel.as_deref(), Some("Lofi Girl"));
        assert_eq!(
            stream.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/x/hq.jpg")
        );
        assert_eq!((stream.width, stream.height), (Some(1280), Some(720)));
        assert_eq!(stream.inputs.len(), 2);
        assert_eq!(stream.inputs[0].url, "https://manifest.example/video.m3u8");
        assert_eq!(
            stream.inputs[0].headers,
            vec![("User-Agent".to_string(), "UA".to_string())],
            "un en-tête qui casserait le bloc -headers est écarté"
        );
        assert_eq!(stream.inputs[1].url, "https://manifest.example/audio.m3u8");
    }

    #[test]
    fn a_muxed_live_has_one_stream_and_its_title_loses_the_date() {
        let json = r#"{"is_live": true, "title": "Ranked grind 2026-11-30 21:05",
            "uploader": "streamer", "url": "https://usher.example/live.m3u8",
            "http_headers": {"Referer": "https://www.twitch.tv/"}, "height": 720}"#;
        let LiveProbe::Online(stream) = parse_probe(json).unwrap() else {
            panic!("live attendu");
        };
        assert_eq!(stream.title.as_deref(), Some("Ranked grind"));
        assert_eq!(stream.channel.as_deref(), Some("streamer"));
        assert_eq!(stream.inputs.len(), 1);
        assert_eq!(
            stream.inputs[0].headers,
            vec![("Referer".to_string(), "https://www.twitch.tv/".to_string())]
        );
    }

    #[test]
    fn any_other_status_is_offline() {
        for status in ["was_live", "is_upcoming", "post_live", "not_live"] {
            let json = format!(
                r#"{{"live_status": "{status}", "is_live": true, "url": "https://x.example/a"}}"#
            );
            assert_eq!(parse_probe(&json).unwrap(), LiveProbe::Offline, "{status}");
        }
        assert_eq!(
            parse_probe(r#"{"is_live": false, "url": "https://x.example/a"}"#).unwrap(),
            LiveProbe::Offline
        );
        assert_eq!(parse_probe("{}").unwrap(), LiveProbe::Offline);
    }

    #[test]
    fn a_live_without_a_web_stream_is_an_error() {
        for json in [
            r#"{"live_status": "is_live"}"#,
            r#"{"live_status": "is_live", "url": "file:///etc/passwd"}"#,
            r#"{"live_status": "is_live", "requested_formats": [
                {"url": "https://a.example/v"}, {"url": "rtmp://a.example/a"}]}"#,
            r#"{"live_status": "is_live", "requested_formats": [
                {"url": "https://a.example/1"}, {"url": "https://a.example/2"},
                {"url": "https://a.example/3"}]}"#,
            "not json",
        ] {
            assert!(parse_probe(json).is_err(), "{json}");
        }
    }

    #[test]
    fn offline_messages_are_recognised() {
        for message in [
            "ERROR: [twitch:stream] lofigirl: The channel is not currently live",
            "ERROR: [tiktok:live] user: The channel is not currently live",
            "ERROR: [youtube] x: This live event will begin in 3 hours.",
            "ERROR: [youtube] x: Premieres in 2 days",
            "ERROR: [youtube] x: This live event has ended.",
        ] {
            assert!(says_offline(message), "{message}");
        }
        assert!(!says_offline("ERROR: [youtube] x: Video unavailable"));
        assert!(!says_offline("HTTP Error 403: Forbidden"));
    }

    #[test]
    fn the_live_status_line_of_a_live_is_detected() {
        assert!(ytdlp_skipped_live("[lc-media] live_status=is_live\r\n"));
        for stdout in [
            "[lc-media] live_status=not_live\nMe at the zoo\n/tmp/x/download.mp4\n",
            "[lc-media] live_status=was_live\n",
            "title [lc-media] live_status=is_live\n",
            "",
        ] {
            assert!(!ytdlp_skipped_live(stdout), "{stdout}");
        }
    }

    #[test]
    fn the_format_selector_caps_the_height() {
        assert!(live_format_selector(1080).contains("height<=?720"));
        assert!(live_format_selector(480).contains("height<=?480"));
        assert!(!live_format_selector(480).contains("720"));
        assert!(live_format_selector(1080).ends_with("/b"));
    }

    /// TikTok refuses its HLS playlist to anyone but its player (403) and
    /// serves its FLV stream: a TikTok live takes the direct HTTPS stream
    /// first; the other platforms keep the common selector.
    #[test]
    fn a_tiktok_live_prefers_its_direct_stream() {
        let config = MediaConfig::default();
        let selector = |url: &str| {
            let args = probe_args(&config, url);
            let at = args.iter().position(|arg| arg == "--format").unwrap();
            args[at + 1].clone()
        };
        let common = live_format_selector(config.video.max_height);
        assert_eq!(
            selector("https://www.tiktok.com/@x/live"),
            format!("b[protocol=https]/{common}")
        );
        assert_eq!(selector("https://www.twitch.tv/x"), common);
        assert_eq!(selector("https://www.youtube.com/@x/live"), common);
    }

    #[test]
    fn the_probe_url_comes_last_after_double_dash() {
        let config = MediaConfig::default();
        let args = probe_args(&config, "-https://www.twitch.tv/x");
        assert_eq!(args[args.len() - 2], "--");
        assert_eq!(args[args.len() - 1], "-https://www.twitch.tv/x");
        assert!(args.contains(&"--dump-single-json".to_string()));
        assert!(args.contains(&"--skip-download".to_string()));
    }

    #[test]
    fn cookies_go_before_the_url() {
        let config = MediaConfig::default();
        let mut args = probe_args(&config, "https://www.tiktok.com/@x/live");
        let before = args.len();
        insert_cookies(&mut args, "C:/tmp/cookies.txt");
        assert_eq!(args.len(), before + 2);
        assert_eq!(
            args[before - 2..],
            [
                "--cookies",
                "C:/tmp/cookies.txt",
                "--",
                "https://www.tiktok.com/@x/live"
            ]
        );
    }

    #[test]
    fn each_platform_gets_its_own_cookie() {
        let mut config = MediaConfig::default();
        config.tools.tiktok_cookie = Some("sessionid=t".to_string());
        config.tools.youtube_cookie = Some("SID=y".to_string());
        assert_eq!(
            live_cookie(&config, "https://www.tiktok.com/@x/live"),
            Some(("sessionid=t", ".tiktok.com"))
        );
        assert_eq!(
            live_cookie(&config, "https://www.youtube.com/@x/live"),
            Some(("SID=y", ".youtube.com"))
        );
        assert_eq!(live_cookie(&config, "https://www.twitch.tv/x"), None);
        config.tools.tiktok_cookie = Some("  ".to_string());
        config.tools.youtube_cookie = Some(String::new());
        assert_eq!(live_cookie(&config, "https://www.tiktok.com/@x/live"), None);
        assert_eq!(
            live_cookie(&config, "https://www.youtube.com/@x/live"),
            None
        );
    }

    #[test]
    fn relay_args_copy_one_muxed_stream() {
        let args = relay_args(&[LiveInput {
            url: "https://usher.example/live.m3u8".to_string(),
            headers: vec![("Referer".to_string(), "https://www.twitch.tv/".to_string())],
        }]);
        let joined = args.join(" ");
        assert!(joined.contains("-headers Referer: https://www.twitch.tv/\r\n -i"));
        assert!(joined.contains("-map 0:v:0 -map 0:a:0?"));
        assert!(joined.contains("-c copy"));
        assert!(joined.contains("frag_keyframe+empty_moov+default_base_moof"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
        let protocols = args
            .iter()
            .position(|arg| arg == "-protocol_whitelist")
            .unwrap();
        assert!(!args[protocols + 1].contains("file"));
    }

    #[test]
    fn relay_args_join_a_video_and_an_audio_stream() {
        let input = |url: &str| LiveInput {
            url: url.to_string(),
            headers: Vec::new(),
        };
        let args = relay_args(&[input("https://a.example/v"), input("https://a.example/a")]);
        let joined = args.join(" ");
        assert!(joined.contains("-i https://a.example/v"));
        assert!(joined.contains("-i https://a.example/a"));
        assert!(joined.contains("-map 0:v:0 -map 1:a:0"));
        assert!(!args.contains(&"-headers".to_string()));
    }

    #[test]
    fn relay_args_from_stdin_read_mpeg_ts_on_standard_input() {
        let args = relay_args_from_stdin();
        let joined = args.join(" ");
        assert!(joined.starts_with("-hide_banner -nostdin -loglevel error "));
        assert!(joined.contains("-f mpegts -i pipe:0 -map 0:v:0 -map 0:a:0? -c copy"));
        assert!(joined.contains("frag_keyframe+empty_moov+default_base_moof"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
        assert!(!args.contains(&"-protocol_whitelist".to_string()));
    }

    fn mp4_box(kind: [u8; 4], payload_len: usize) -> Vec<u8> {
        let mut bytes = u32::try_from(payload_len + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        bytes.extend_from_slice(&kind);
        bytes.extend(std::iter::repeat_n(kind[0], payload_len));
        bytes
    }

    fn stream() -> (Vec<u8>, Vec<u8>, Vec<Vec<u8>>) {
        let init = [mp4_box(*b"ftyp", 20), mp4_box(*b"moov", 300)].concat();
        let fragments = vec![
            [mp4_box(*b"moof", 40), mp4_box(*b"mdat", 1_000)].concat(),
            [mp4_box(*b"moof", 44), mp4_box(*b"mdat", 2_000)].concat(),
            [
                mp4_box(*b"styp", 12),
                mp4_box(*b"moof", 40),
                mp4_box(*b"mdat", 10),
            ]
            .concat(),
        ];
        let all = [init.clone(), fragments.concat()].concat();
        (all, init, fragments)
    }

    #[test]
    fn splitter_cuts_init_and_fragments_whatever_the_chunk_size() {
        let (all, init, fragments) = stream();
        let mut expected = vec![Mp4Chunk::Init(init)];
        expected.extend(fragments.into_iter().map(Mp4Chunk::Fragment));
        for chunk_size in [1, 7, 8, 64, 1_000, all.len()] {
            let mut splitter = Mp4FragmentSplitter::new();
            let mut chunks = Vec::new();
            for piece in all.chunks(chunk_size) {
                chunks.extend(splitter.push(piece).unwrap());
            }
            assert_eq!(chunks, expected, "morceaux de {chunk_size} octets");
        }
    }

    #[test]
    fn splitter_waits_for_the_whole_fragment() {
        let (all, init, _) = stream();
        let first_fragment_end = init.len() + 48 + 1_008;
        let mut splitter = Mp4FragmentSplitter::new();
        let chunks = splitter.push(&all[..first_fragment_end - 1]).unwrap();
        assert_eq!(chunks, vec![Mp4Chunk::Init(init)], "mdat incomplet");
        let chunks = splitter
            .push(&all[first_fragment_end - 1..first_fragment_end])
            .unwrap();
        assert_eq!(chunks.len(), 1);
        assert!(matches!(&chunks[0], Mp4Chunk::Fragment(bytes) if bytes.len() == 48 + 1_008));
    }

    #[test]
    fn splitter_accepts_a_fragment_of_several_megabytes() {
        let init = [mp4_box(*b"ftyp", 20), mp4_box(*b"moov", 300)].concat();
        let fragment = [mp4_box(*b"moof", 40), mp4_box(*b"mdat", 3_000_000)].concat();
        let chunks = Mp4FragmentSplitter::new()
            .push(&[init.clone(), fragment.clone()].concat())
            .unwrap();
        assert_eq!(
            chunks,
            vec![Mp4Chunk::Init(init), Mp4Chunk::Fragment(fragment)]
        );
    }

    #[test]
    fn splitter_keeps_boxes_of_the_init_and_empty_boxes() {
        // An `mdat` before the first `moof` belongs to the init segment, and
        // an empty box (header only) is a whole box.
        let init = [
            mp4_box(*b"ftyp", 20),
            mp4_box(*b"mdat", 6),
            mp4_box(*b"moov", 30),
        ]
        .concat();
        let fragment = [mp4_box(*b"moof", 40), mp4_box(*b"mdat", 0)].concat();
        let chunks = Mp4FragmentSplitter::new()
            .push(&[init.clone(), fragment.clone()].concat())
            .unwrap();
        assert_eq!(
            chunks,
            vec![Mp4Chunk::Init(init), Mp4Chunk::Fragment(fragment)]
        );
    }

    #[test]
    fn splitter_waits_for_a_box_of_the_largest_size() {
        let mut header = u32::try_from(MAX_RELAY_BOX_BYTES)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        header.extend_from_slice(b"mdat");
        let data = [mp4_box(*b"ftyp", 4), mp4_box(*b"moof", 8), header].concat();
        let chunks = Mp4FragmentSplitter::new().push(&data).unwrap();
        assert_eq!(chunks, vec![Mp4Chunk::Init(mp4_box(*b"ftyp", 4))]);
    }

    #[test]
    fn splitter_reads_a_64_bit_header_byte_by_byte() {
        // An empty `mdat` whose size is written on 64 bits: 16 bytes in all.
        let mut empty = 1u32.to_be_bytes().to_vec();
        empty.extend_from_slice(b"mdat");
        empty.extend_from_slice(&16u64.to_be_bytes());
        let data = [mp4_box(*b"ftyp", 4), mp4_box(*b"moof", 8), empty.clone()].concat();
        let mut splitter = Mp4FragmentSplitter::new();
        let mut chunks = Vec::new();
        for byte in &data {
            chunks.extend(splitter.push(std::slice::from_ref(byte)).unwrap());
        }
        assert_eq!(
            chunks,
            vec![
                Mp4Chunk::Init(mp4_box(*b"ftyp", 4)),
                Mp4Chunk::Fragment([mp4_box(*b"moof", 8), empty].concat()),
            ]
        );
    }

    #[test]
    fn splitter_reads_a_64_bit_box_size() {
        let mut large = 1u32.to_be_bytes().to_vec();
        large.extend_from_slice(b"mdat");
        large.extend_from_slice(&(16u64 + 4).to_be_bytes());
        large.extend_from_slice(&[9, 9, 9, 9]);
        let data = [mp4_box(*b"ftyp", 4), mp4_box(*b"moof", 8), large.clone()].concat();
        let chunks = Mp4FragmentSplitter::new().push(&data).unwrap();
        assert_eq!(
            chunks,
            vec![
                Mp4Chunk::Init(mp4_box(*b"ftyp", 4)),
                Mp4Chunk::Fragment([mp4_box(*b"moof", 8), large].concat()),
            ]
        );
    }

    #[test]
    fn splitter_refuses_broken_box_sizes() {
        for header in [
            [0u8, 0, 0, 0],
            [0, 0, 0, 7],
            u32::try_from(MAX_RELAY_BOX_BYTES + 1)
                .unwrap()
                .to_be_bytes(),
        ] {
            let mut data = header.to_vec();
            data.extend_from_slice(b"moof");
            assert!(
                Mp4FragmentSplitter::new().push(&data).is_err(),
                "{header:?}"
            );
        }
    }

    #[test]
    fn strip_live_date_only_removes_a_trailing_date() {
        assert_eq!(strip_live_date("Radio 2026-11-30 13:30"), "Radio");
        assert_eq!(strip_live_date("Radio 2026-11-30"), "Radio 2026-11-30");
        assert_eq!(strip_live_date("2026-11-30 13:30"), "2026-11-30 13:30");
        // A title that is only the date keeps it.
        assert_eq!(strip_live_date(" 2026-11-30 13:30"), " 2026-11-30 13:30");
        assert_eq!(
            strip_live_date("Radio x026-11-30 13:30"),
            "Radio x026-11-30 13:30"
        );
    }
}
