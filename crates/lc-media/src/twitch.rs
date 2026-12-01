//! Twitch lives without their stitched ads.
//!
//! Twitch stitches ads into the HLS playlist of an anonymous viewer: 30 s at
//! the start of every session, more when the streamer runs a break. Ad
//! segments come in another resolution behind an `EXT-X-DISCONTINUITY`, and
//! ffmpeg copying the stream into one MP4 dies at that switch. So the relay
//! reads a Twitch playlist itself and hands ffmpeg only the live's own
//! segments (MPEG-TS, read on its standard input, see [`relay_args_from_stdin`]).
//!
//! A segment belongs to the live when Twitch titles it `live`
//! (`#EXTINF:2.000,live`); ad segments are titled after their source
//! (`Amazon|…`). An ad break shows as a pause of the picture.
//!
//! [`relay_args_from_stdin`]: crate::live::relay_args_from_stdin

use std::time::Duration;

use tokio::io::{AsyncWrite, AsyncWriteExt};
use url::Url;

use crate::error::{MediaError, MediaErrorCode, MediaResult};

/// Segments a relay starts with when the live is already running: the same
/// few seconds of margin as a player joining a relay.
pub const START_SEGMENTS: usize = 3;

/// Failed playlist reads in a row before the feed gives up (the relay then
/// probes the live again).
const MAX_PLAYLIST_FAILURES: u32 = 3;

/// Failed segment reads in a row before the feed gives up (a run of them
/// means the token expired or the CDN is down, not a lost picture).
const MAX_SEGMENT_FAILURES: u32 = 5;

/// Longest wait for a playlist.
const PLAYLIST_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest wait for a segment.
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Largest playlist read (a Twitch playlist is a few kilobytes).
const MAX_PLAYLIST_BYTES: usize = 1024 * 1024;

/// Largest segment read (two seconds of 1080p60 are a few megabytes).
const MAX_SEGMENT_BYTES: usize = 64 * 1024 * 1024;

/// Target duration of a playlist that gives none.
const DEFAULT_TARGET_DURATION: Duration = Duration::from_secs(2);

/// Shortest and longest pause between two playlist reads.
const MIN_POLL: Duration = Duration::from_secs(1);
const MAX_POLL: Duration = Duration::from_secs(5);

/// One segment of a media playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsSegment {
    /// Media sequence number.
    pub sequence: u64,
    /// Absolute URL of the segment.
    pub url: String,
    /// `true` for the live's own segments, `false` for ads.
    pub live: bool,
}

/// A media playlist, as far as the relay needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaPlaylist {
    /// Segments in order.
    pub segments: Vec<HlsSegment>,
    /// `#EXT-X-TARGETDURATION` (2 s when absent or unreadable).
    pub target_duration: Duration,
    /// `#EXT-X-ENDLIST`: the live is over.
    pub ended: bool,
}

/// Reads a media playlist; relative segment URLs are resolved against `base`.
pub fn parse_media_playlist(text: &str, base: &Url) -> MediaResult<MediaPlaylist> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    if lines.next() != Some("#EXTM3U") {
        return Err(MediaError::new(
            MediaErrorCode::InvalidMedia,
            "la playlist du direct est illisible",
        ));
    }
    let mut playlist = MediaPlaylist {
        segments: Vec::new(),
        target_duration: DEFAULT_TARGET_DURATION,
        ended: false,
    };
    let mut sequence = 0u64;
    let mut live = false;
    for line in lines {
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = value.trim().parse().unwrap_or(sequence);
        } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(seconds) = value.trim().parse::<u64>() {
                playlist.target_duration = Duration::from_secs(seconds);
            }
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            let title = value.split_once(',').map_or("", |(_, title)| title);
            live = title.trim_start().starts_with("live");
        } else if line == "#EXT-X-ENDLIST" {
            playlist.ended = true;
        } else if !line.is_empty() && !line.starts_with('#') {
            let url = base.join(line).map_err(|error| {
                MediaError::new(
                    MediaErrorCode::InvalidMedia,
                    format!("segment du direct illisible : {error}"),
                )
            })?;
            playlist.segments.push(HlsSegment {
                sequence,
                url: url.into(),
                live,
            });
            sequence = sequence.saturating_add(1);
            live = false;
        }
    }
    Ok(playlist)
}

/// Which segments of the successive playlists are new and belong to the live.
#[derive(Debug, Default)]
pub struct SegmentCursor {
    next: Option<u64>,
}

impl SegmentCursor {
    /// Nothing read yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// URLs of the live segments of `playlist` not handed out yet. The first
    /// call starts at the live edge (the last [`START_SEGMENTS`]); so does a
    /// playlist numbered entirely before the previous call, the server having
    /// started its numbering over.
    pub fn take(&mut self, playlist: &MediaPlaylist) -> Vec<String> {
        let numbering_restarted = self.next.is_some_and(|next| {
            playlist
                .segments
                .last()
                .is_some_and(|last| last.sequence.saturating_add(1) < next)
        });
        if numbering_restarted {
            self.next = None;
        }
        let live = playlist.segments.iter().filter(|segment| segment.live);
        let taken: Vec<&HlsSegment> = match self.next {
            Some(next) => live.filter(|segment| segment.sequence >= next).collect(),
            None => {
                let live: Vec<&HlsSegment> = live.collect();
                live[live.len().saturating_sub(START_SEGMENTS)..].to_vec()
            }
        };
        if let Some(last) = taken.last() {
            self.next = Some(last.sequence.saturating_add(1));
        }
        taken
            .into_iter()
            .map(|segment| segment.url.clone())
            .collect()
    }
}

/// Writes the live segments of a Twitch playlist to `out` as they come,
/// ads left out, until the playlist ends (`Ok`) or cannot be read
/// [`MAX_PLAYLIST_FAILURES`] times in a row, [`MAX_SEGMENT_FAILURES`]
/// segments in a row cannot be read, or `out` refuses bytes (`Err`).
pub async fn feed_live<W: AsyncWrite + Unpin>(
    client: &reqwest::Client,
    playlist_url: &str,
    headers: &[(String, String)],
    out: &mut W,
) -> MediaResult<()> {
    let base = Url::parse(playlist_url).map_err(|error| {
        MediaError::new(
            MediaErrorCode::InvalidMedia,
            format!("adresse de la playlist illisible : {error}"),
        )
    })?;
    let mut cursor = SegmentCursor::new();
    let mut failures = 0u32;
    let mut segment_failures = 0u32;
    loop {
        let read = fetch(client, &base, headers, PLAYLIST_TIMEOUT, MAX_PLAYLIST_BYTES)
            .await
            .and_then(|bytes| parse_media_playlist(&String::from_utf8_lossy(&bytes), &base));
        let pause = match read {
            Ok(playlist) => {
                failures = 0;
                for url in cursor.take(&playlist) {
                    let Ok(segment_url) = Url::parse(&url) else {
                        continue;
                    };
                    match fetch(
                        client,
                        &segment_url,
                        headers,
                        SEGMENT_TIMEOUT,
                        MAX_SEGMENT_BYTES,
                    )
                    .await
                    {
                        Ok(bytes) => {
                            out.write_all(&bytes).await.map_err(|error| {
                                MediaError::new(
                                    MediaErrorCode::DownloadFailed,
                                    format!("le relais ne lit plus le direct : {error}"),
                                )
                            })?;
                            segment_failures = 0;
                        }
                        // A lost segment is a skip in the picture; a run of
                        // them means the live is not coming back.
                        Err(error) => {
                            segment_failures += 1;
                            if segment_failures >= MAX_SEGMENT_FAILURES {
                                return Err(error);
                            }
                            tracing::warn!(%error, "segment Twitch perdu");
                        }
                    }
                }
                if playlist.ended {
                    return Ok(());
                }
                (playlist.target_duration / 2).clamp(MIN_POLL, MAX_POLL)
            }
            Err(error) => {
                failures += 1;
                if failures >= MAX_PLAYLIST_FAILURES {
                    return Err(error);
                }
                DEFAULT_TARGET_DURATION / 2
            }
        };
        tokio::time::sleep(pause).await;
    }
}

/// Reads `url` whole, within `timeout` and `limit` bytes.
async fn fetch(
    client: &reqwest::Client,
    url: &Url,
    headers: &[(String, String)],
    timeout: Duration,
    limit: usize,
) -> MediaResult<Vec<u8>> {
    let failed = |message: String| MediaError::new(MediaErrorCode::DownloadFailed, message);
    let read = async {
        let mut request = client.get(url.clone());
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let mut response = request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| failed(format!("lecture du direct impossible : {error}")))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| failed(format!("lecture du direct coupée : {error}")))?
        {
            if bytes.len() + chunk.len() > limit {
                return Err(failed("réponse du direct trop grande".to_owned()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    };
    tokio::time::timeout(timeout, read)
        .await
        .map_err(|_| MediaError::new(MediaErrorCode::DownloadTimeout, "le direct ne répond plus"))?
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://video.example/v1/playlist/abc.m3u8").unwrap()
    }

    /// The shape of a Twitch playlist at the start of a session: an ad,
    /// then the live (URLs made up).
    const AD_THEN_LIVE: &str = "#EXTM3U\n\
        #EXT-X-VERSION:3\n\
        #EXT-X-TARGETDURATION:5\n\
        #EXT-X-MEDIA-SEQUENCE:40\n\
        #EXT-X-DATERANGE:ID=\"stitched-ad-1\",CLASS=\"twitch-stitched-ad\",DURATION=4.000\n\
        #EXT-X-DISCONTINUITY\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-12-01T14:30:38.179Z\n\
        #EXTINF:2.000,Amazon|2474283100495.0\n\
        https://ads.example/segment/a1\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-12-01T14:30:40.179Z\n\
        #EXTINF:2.000,Amazon|2474283100495.0\n\
        https://ads.example/segment/a2\n\
        #EXT-X-DISCONTINUITY\n\
        #EXT-X-TWITCH-LIVE-SEQUENCE:42149\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-12-01T14:31:08.414Z\n\
        #EXTINF:2.000,live\n\
        https://video.example/segment/l1\n\
        #EXTINF:2.000,live\n\
        segment/l2\n";

    #[test]
    fn a_playlist_tells_ads_from_the_live() {
        let playlist = parse_media_playlist(AD_THEN_LIVE, &base()).unwrap();
        assert_eq!(playlist.target_duration, Duration::from_secs(5));
        assert!(!playlist.ended);
        assert_eq!(
            playlist.segments,
            vec![
                HlsSegment {
                    sequence: 40,
                    url: "https://ads.example/segment/a1".to_owned(),
                    live: false,
                },
                HlsSegment {
                    sequence: 41,
                    url: "https://ads.example/segment/a2".to_owned(),
                    live: false,
                },
                HlsSegment {
                    sequence: 42,
                    url: "https://video.example/segment/l1".to_owned(),
                    live: true,
                },
                HlsSegment {
                    sequence: 43,
                    url: "https://video.example/v1/playlist/segment/l2".to_owned(),
                    live: true,
                },
            ]
        );
    }

    #[test]
    fn a_playlist_ends_and_has_defaults() {
        let playlist = parse_media_playlist(
            "#EXTM3U\r\n#EXTINF:2.0,live\r\nhttps://v.example/s\r\n#EXT-X-ENDLIST\r\n",
            &base(),
        )
        .unwrap();
        assert!(playlist.ended);
        assert_eq!(playlist.target_duration, Duration::from_secs(2));
        assert_eq!(playlist.segments[0].sequence, 0);
        assert_eq!(playlist.segments[0].url, "https://v.example/s");
        // A segment without #EXTINF is not the live's.
        let playlist = parse_media_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:x\nhttps://v.example/s\n",
            &base(),
        )
        .unwrap();
        assert!(!playlist.segments[0].live);
        assert_eq!(playlist.target_duration, Duration::from_secs(2));
    }

    #[test]
    fn what_is_not_a_playlist_is_refused() {
        for text in ["", "<html>", "EXTM3U\n#EXTINF:2,live\nx"] {
            assert!(parse_media_playlist(text, &base()).is_err(), "{text:?}");
        }
        // A segment URL that cannot be resolved is refused too.
        assert!(parse_media_playlist("#EXTM3U\n#EXTINF:2,live\nhttp://[::1\n", &base()).is_err());
    }

    fn playlist(segments: &[(u64, bool)]) -> MediaPlaylist {
        MediaPlaylist {
            segments: segments
                .iter()
                .map(|(sequence, live)| HlsSegment {
                    sequence: *sequence,
                    url: format!("s{sequence}"),
                    live: *live,
                })
                .collect(),
            target_duration: Duration::from_secs(2),
            ended: false,
        }
    }

    #[test]
    fn the_cursor_skips_the_opening_ad_then_follows_the_live() {
        let mut cursor = SegmentCursor::new();
        assert!(cursor.take(&playlist(&[(0, false), (1, false)])).is_empty());
        assert!(cursor
            .take(&playlist(&[(0, false), (1, false), (2, false)]))
            .is_empty());
        assert_eq!(
            cursor.take(&playlist(&[(1, false), (2, false), (3, true), (4, true)])),
            ["s3", "s4"]
        );
        // Already handed out, nothing new.
        assert!(cursor.take(&playlist(&[(3, true), (4, true)])).is_empty());
        // A break: its ads are skipped, the live resumes.
        assert_eq!(
            cursor.take(&playlist(&[(4, true), (5, false), (6, false), (7, true)])),
            ["s7"]
        );
    }

    #[test]
    fn the_cursor_starts_a_running_live_at_its_edge() {
        let mut cursor = SegmentCursor::new();
        let running: Vec<(u64, bool)> = (10..20).map(|sequence| (sequence, true)).collect();
        assert_eq!(cursor.take(&playlist(&running)), ["s17", "s18", "s19"]);
        assert_eq!(cursor.take(&playlist(&[(19, true), (20, true)])), ["s20"]);
        // Fewer live segments than the margin: all of them.
        let mut cursor = SegmentCursor::new();
        assert_eq!(cursor.take(&playlist(&[(5, false), (6, true)])), ["s6"]);
        // An empty playlist leaves the cursor where it was.
        assert!(cursor.take(&playlist(&[])).is_empty());
        assert_eq!(cursor.take(&playlist(&[(6, true), (7, true)])), ["s7"]);
    }

    #[test]
    fn the_cursor_follows_a_numbering_that_starts_over() {
        let mut cursor = SegmentCursor::new();
        assert_eq!(
            cursor.take(&playlist(&[(100, true), (101, true)])),
            ["s100", "s101"]
        );
        // The server restarted its numbering well behind what was already
        // handed out: the cursor re-anchors at the live edge.
        assert_eq!(
            cursor.take(&playlist(&[(0, true), (1, true), (2, true), (3, true)])),
            ["s1", "s2", "s3"]
        );
        assert_eq!(cursor.take(&playlist(&[(3, true), (4, true)])), ["s4"]);
        assert_eq!(cursor.take(&playlist(&[(5, true)])), ["s5"]);
        // Last sequence + 1 == next: nothing new, and no re-anchor (which
        // would hand the segment out twice).
        assert!(cursor.take(&playlist(&[(5, true)])).is_empty());
    }

    /// What [`serve`] answers.
    enum Serving {
        /// The next playlist of the list (the last one again once they run
        /// out); any other path serves the bytes named after it.
        Playlists(Vec<String>),
        /// Every request fails.
        Nothing,
        /// A live playlist that gains one segment per read, while every
        /// segment path fails (an expired token, a dead CDN).
        FailingSegments,
        /// Every request answers `body` (the fetch size tests).
        Body(Vec<u8>),
        /// `playlist` at `/live.m3u8`, `segment` at every other path (the
        /// size-limit test, whose playlist and segment are both large).
        BigPlaylist { playlist: String, segment: Vec<u8> },
        /// `playlist` at `/live.m3u8`; segment paths answer their
        /// upper-cased name, except `failing`, which fails.
        OneSegmentFails {
            playlist: String,
            failing: &'static str,
        },
    }

    /// A tiny HTTP server: each request for `/live.m3u8` serves according to
    /// `serving`, other paths serve the bytes named after them.
    async fn serve(serving: Serving) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut served = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut request = vec![0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, body) = match &serving {
                    Serving::Nothing => ("500 Internal Server Error", Vec::new()),
                    Serving::Body(bytes) => ("200 OK", bytes.clone()),
                    Serving::BigPlaylist { playlist, .. } if path == "/live.m3u8" => {
                        ("200 OK", playlist.clone().into_bytes())
                    }
                    Serving::BigPlaylist { segment, .. } => ("200 OK", segment.clone()),
                    Serving::OneSegmentFails { playlist, .. } if path == "/live.m3u8" => {
                        ("200 OK", playlist.clone().into_bytes())
                    }
                    Serving::OneSegmentFails { failing, .. }
                        if path.trim_start_matches('/') == *failing =>
                    {
                        ("500 Internal Server Error", Vec::new())
                    }
                    Serving::OneSegmentFails { .. } => (
                        "200 OK",
                        path.trim_start_matches('/').to_uppercase().into_bytes(),
                    ),
                    Serving::FailingSegments if path != "/live.m3u8" => {
                        ("500 Internal Server Error", Vec::new())
                    }
                    Serving::FailingSegments => {
                        let first = served;
                        served += 1;
                        let mut playlist = format!(
                            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n\
                             #EXT-X-MEDIA-SEQUENCE:{first}\n"
                        );
                        for sequence in first..first + 4 {
                            playlist.push_str(&format!("#EXTINF:1,live\nsegment/{sequence}\n"));
                        }
                        ("200 OK", playlist.into_bytes())
                    }
                    Serving::Playlists(playlists) if path == "/live.m3u8" => {
                        let index = served.min(playlists.len() - 1);
                        served += 1;
                        ("200 OK", playlists[index].clone().into_bytes())
                    }
                    Serving::Playlists(_) => (
                        "200 OK",
                        path.trim_start_matches('/').to_uppercase().into_bytes(),
                    ),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                drop(socket.write_all(head.as_bytes()).await);
                drop(socket.write_all(&body).await);
            }
        });
        format!("http://{addr}/live.m3u8")
    }

    #[tokio::test]
    async fn the_feed_writes_the_live_segments_only() {
        let playlists = vec![
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,Amazon|1\nad1\n".to_owned(),
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,Amazon|1\nad1\n\
             #EXT-X-DISCONTINUITY\n#EXTINF:1,live\nl1\n"
                .to_owned(),
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:1,live\nl1\n\
             #EXTINF:1,Amazon|2\nad2\n#EXTINF:1,live\nl2\n#EXT-X-ENDLIST\n"
                .to_owned(),
        ];
        let url = serve(Serving::Playlists(playlists)).await;
        let mut out = Vec::new();
        let headers = [("User-Agent".to_owned(), "test".to_owned())];
        tokio::time::timeout(
            Duration::from_secs(20),
            feed_live(&reqwest::Client::new(), &url, &headers, &mut out),
        )
        .await
        .expect("la fin de la playlist arrête le flux")
        .expect("flux complet");
        assert_eq!(out, b"L1L2");
    }

    #[tokio::test]
    async fn the_feed_gives_up_when_the_playlist_keeps_failing() {
        let url = serve(Serving::Nothing).await;
        let mut out = Vec::new();
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            feed_live(&reqwest::Client::new(), &url, &[], &mut out),
        )
        .await
        .expect("abandon dans les temps");
        assert!(result.is_err());
        assert!(out.is_empty());
        // It retried: two pauses of the default target duration's half.
        assert!(started.elapsed() >= Duration::from_secs(2));
        // Not two doubled pauses: the retry pause is half the target
        // duration, and it is waited twice.
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    #[tokio::test]
    async fn the_feed_gives_up_when_every_segment_fails() {
        let url = serve(Serving::FailingSegments).await;
        let mut out = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            feed_live(&reqwest::Client::new(), &url, &[], &mut out),
        )
        .await
        .expect("abandon dans les temps");
        assert!(result.is_err());
        assert!(out.is_empty());
    }

    /// A playlist padded with comments to about 8 KiB, above a limit of
    /// `1024 + 1024` bytes, and one 2 MiB live segment, above a limit of
    /// `64 + 1024 * 1024` (or smaller): both are well under the real limits.
    #[tokio::test]
    async fn the_feed_reads_a_padded_playlist_and_a_large_segment() {
        let segment = vec![b'S'; 2 * 1024 * 1024];
        let mut playlist =
            String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,live\nsegment/big\n");
        while playlist.len() < 8 * 1024 {
            playlist.push_str("#padding padding padding padding\n");
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        let url = serve(Serving::BigPlaylist {
            playlist,
            segment: segment.clone(),
        })
        .await;
        let mut out = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(20),
            feed_live(&reqwest::Client::new(), &url, &[], &mut out),
        )
        .await
        .expect("la fin de la playlist arrête le flux")
        .expect("flux complet");
        assert_eq!(out, segment);
    }

    #[tokio::test]
    async fn fetch_accepts_a_body_of_exactly_the_limit() {
        let body = vec![b'x'; 16];
        let url = Url::parse(&serve(Serving::Body(body.clone())).await).unwrap();
        let read = fetch(
            &reqwest::Client::new(),
            &url,
            &[],
            Duration::from_secs(5),
            16,
        )
        .await
        .expect("un corps de la taille de la limite passe");
        assert_eq!(read, body);
    }

    #[tokio::test]
    async fn fetch_refuses_a_body_past_the_limit() {
        // 17 bytes (limit + 1) and 32 bytes (2 * limit), each sent whole.
        for len in [17, 32] {
            let url = Url::parse(&serve(Serving::Body(vec![b'x'; len])).await).unwrap();
            let result = fetch(
                &reqwest::Client::new(),
                &url,
                &[],
                Duration::from_secs(5),
                16,
            )
            .await;
            assert!(result.is_err(), "un corps de {len} octets est refusé");
        }
    }

    #[tokio::test]
    async fn the_feed_survives_one_lost_segment() {
        let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n\
             #EXTINF:1,live\ns0\n#EXTINF:1,live\ns1\n#EXTINF:1,live\ns2\n\
             #EXT-X-ENDLIST\n";
        let url = serve(Serving::OneSegmentFails {
            playlist: playlist.to_owned(),
            failing: "s1",
        })
        .await;
        let mut out = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            feed_live(&reqwest::Client::new(), &url, &[], &mut out),
        )
        .await
        .expect("la fin de la playlist arrête le flux");
        assert!(result.is_ok(), "un segment perdu ne coupe pas le flux");
        assert_eq!(out, b"S0S2");
    }
}
