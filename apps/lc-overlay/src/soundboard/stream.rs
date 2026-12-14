//! A soundboard sound fetched while it plays: nothing of it is written on
//! the disk, and nothing is kept once it is over.
//!
//! A play opens the sound's signed URL ([`HttpSource`]: the response read as
//! it arrives, a `Range` request to go on after a dropped connection or to
//! seek), decodes it block by block ([`lc_audio::decode::decode_stream`])
//! into a [`lc_audio::feed`] of [`FEED_FRAMES`], and hands that feed to the
//! engine once [`START_FRAMES`] are in it ([`play`]). The feed is all the
//! memory the sound takes, whatever its length: the decoding waits for the
//! engine to make room, and stops the download as soon as the engine lets
//! the sound go (stopped, cut, forgotten).
//!
//! The server sends a video's sound track alone (`audioUrl`, ADTS), so a
//! sound never downloads a picture; an older server without it leaves the
//! media itself (`mediaUrl`).

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use lc_audio::decode::MediaSource;
use lc_audio::decode::{decode_stream, DecodeError, Flow};
use lc_audio::feed::{feed, FeedWriter};
use lc_audio::loudness::SoundLoudness;
use lc_audio::mixer::Sound;
use lc_audio::{CHANNELS, RATE};
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use reqwest::StatusCode;

/// Frames a sound is fed through: one second (384 KB).
pub const FEED_FRAMES: usize = RATE as usize;
/// Frames decoded before the sound starts, so a slow network does not cut
/// its first syllable: 100 ms.
pub const START_FRAMES: usize = RATE as usize / 10;
/// A seek forward this short reads and drops the bytes on the way rather
/// than opening another request.
const SKIP_BYTES: u64 = 256 * 1024;
/// Connections opened again after a drop, for one sound.
const MAX_REOPENS: u32 = 3;
/// Opening a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Silence of the server before a read gives up (the connection is then
/// opened again where it stopped, when the server allows it): reqwest's
/// blocking timeout applies to each read, not to the whole sound.
const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Wait of the decoding for room in the feed.
const ROOM_POLL: Duration = Duration::from_millis(5);

/// Why a sound could not be fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The signature expired or is refused (401, 403): signed again by a
    /// sync, then tried once more.
    Expired,
    /// The server no longer has it (404, 410).
    Gone,
    /// Another refusal.
    Http(u16),
    /// No answer: DNS, connection, TLS, time out.
    Unreachable,
    /// Not a URL this client can open.
    Invalid,
}

impl FetchError {
    pub fn code(&self) -> String {
        match self {
            FetchError::Expired => "expired".to_owned(),
            FetchError::Gone => "gone".to_owned(),
            FetchError::Http(status) => format!("http_{status}"),
            FetchError::Unreachable => "unreachable".to_owned(),
            FetchError::Invalid => "invalid_link".to_owned(),
        }
    }
}

fn status_error(status: StatusCode) -> FetchError {
    match status.as_u16() {
        401 | 403 => FetchError::Expired,
        404 | 410 => FetchError::Gone,
        other => FetchError::Http(other),
    }
}

/// The client of the sounds, kept so that the connection to the server
/// stays open between two plays (the first syllable comes sooner).
pub fn shared_client() -> Result<&'static Client, FetchError> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let insecure = crate::net::tls::insecure_tls_enabled();
            let config = crate::net::tls::client_config(insecure)?;
            Client::builder()
                .use_preconfigured_tls((*config).clone())
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(READ_TIMEOUT)
                .user_agent(concat!("lc-overlay/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::limited(
                    crate::net::fetch::MAX_REDIRECTS,
                ))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            tracing::warn!(%error, "client des sons de la soundboard impossible");
            FetchError::Unreachable
        })
}

/// A sound's URL read as it arrives, by a symphonia reader: only the
/// response's own buffer is held. A dropped connection is opened again at
/// the byte it stopped at when the server takes `Range` requests, and so is
/// a seek (a short one forward reads through instead).
pub struct HttpSource {
    client: Client,
    url: reqwest::Url,
    body: Option<Response>,
    /// Next byte the reader gets.
    pos: u64,
    /// Length of the file, when the server takes `Range` requests.
    len: Option<u64>,
    reopens: u32,
}

impl std::fmt::Debug for HttpSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSource")
            .field("pos", &self.pos)
            .field("len", &self.len)
            .field("reopens", &self.reopens)
            .finish_non_exhaustive()
    }
}

impl HttpSource {
    /// Opens `url` from its start.
    pub fn open(client: &Client, url: &str) -> Result<HttpSource, FetchError> {
        let url = reqwest::Url::parse(url).map_err(|_| FetchError::Invalid)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(FetchError::Invalid);
        }
        let mut source = HttpSource {
            client: client.clone(),
            url,
            body: None,
            pos: 0,
            len: None,
            reopens: 0,
        };
        let response = source.request(0)?;
        source.len = whole_length(&response);
        source.body = Some(response);
        Ok(source)
    }

    /// The response from byte `from` (the whole file from 0).
    fn request(&self, from: u64) -> Result<Response, FetchError> {
        let mut request = self.client.get(self.url.clone());
        if from > 0 {
            request = request.header(RANGE, format!("bytes={from}-"));
        }
        let response = request.send().map_err(|_| FetchError::Unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_error(status));
        }
        if from > 0 && status != StatusCode::PARTIAL_CONTENT {
            // A server that ignores the range: the reader would get the
            // start of the file again.
            return Err(FetchError::Http(status.as_u16()));
        }
        Ok(response)
    }

    /// Opens the file again at `at`.
    fn reopen(&mut self, at: u64) -> io::Result<()> {
        self.body = None;
        if self.len.is_none() || self.reopens >= MAX_REOPENS {
            return Err(io::Error::other("flux interrompu"));
        }
        self.reopens += 1;
        let response = self
            .request(at)
            .map_err(|error| io::Error::other(error.code()))?;
        self.pos = at;
        self.body = Some(response);
        Ok(())
    }

    /// Reads and drops `count` bytes.
    fn skip(&mut self, count: u64) -> io::Result<()> {
        let mut left = count;
        let mut scratch = [0u8; 8192];
        while left > 0 {
            let want = scratch
                .len()
                .min(usize::try_from(left).unwrap_or(usize::MAX));
            let read = self.read(&mut scratch[..want])?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            left -= read as u64;
        }
        Ok(())
    }
}

/// The file's length, when the server says it takes `Range` requests.
fn whole_length(response: &Response) -> Option<u64> {
    let ranges = response
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
    if !ranges || response.headers().contains_key(CONTENT_RANGE) {
        return None;
    }
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

impl Read for HttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.len.is_some_and(|len| self.pos >= len) {
            return Ok(0);
        }
        loop {
            let Some(body) = self.body.as_mut() else {
                // A reopen that failed: the sound ends where it is.
                return Ok(0);
            };
            match body.read(buf) {
                Ok(0) if self.len.is_some_and(|len| self.pos < len) => {
                    // Closed before the end it announced: go on from here.
                    self.reopen(self.pos)?;
                }
                Ok(read) => {
                    self.pos += read as u64;
                    return Ok(read);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    if self.len.is_none() {
                        return Err(error);
                    }
                    self.reopen(self.pos)?;
                }
            }
        }
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.and_then(|len| len.checked_add_signed(delta)),
        }
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if target == self.pos {
            return Ok(self.pos);
        }
        if target > self.pos && target - self.pos <= SKIP_BYTES {
            self.skip(target - self.pos)?;
            return Ok(self.pos);
        }
        if self.len.is_none() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if self.len.is_some_and(|len| target >= len) {
            self.body = None;
            self.pos = target;
            return Ok(self.pos);
        }
        let reopens = self.reopens;
        self.reopen(target)?;
        // A seek is no failure: it does not use up the reopens.
        self.reopens = reopens;
        Ok(self.pos)
    }
}

impl MediaSource for HttpSource {
    fn is_seekable(&self) -> bool {
        self.len.is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

/// Why a play ended without its sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayFailure {
    Fetch(FetchError),
    /// The file is not a sound this build reads.
    Decode(DecodeError),
}

/// How a play went.
#[derive(Debug, Clone, PartialEq)]
pub struct Played {
    /// The engine took the sound (it may have been stopped since).
    pub started: bool,
    /// The whole sound went through: its loudness in the microphone, when
    /// it has one ([`lc_audio::loudness::mic_loudness`] of the same sound).
    pub loudness: Option<f32>,
    /// It was played to its end (not stopped, not refused).
    pub whole: bool,
}

/// Decodes `source` into a feed and hands it to the engine through `start`
/// once [`START_FRAMES`] are ready (or the whole sound, when shorter);
/// `start` answers whether the engine took it. Returns once the sound is
/// decoded to its end, or as soon as nobody plays it any more.
pub fn play(
    source: Box<dyn MediaSource>,
    duration_ms: u64,
    start: impl FnOnce(Sound) -> bool,
) -> Result<Played, PlayFailure> {
    let (mut writer, reader) = feed(FEED_FRAMES);
    let mut start = Some((start, reader));
    let mut refused = false;
    let mut loudness = SoundLoudness::new();
    let mut hand_over = |writer: &FeedWriter, refused: &mut bool, force: bool| {
        let ready = force || writer.buffered_frames() >= START_FRAMES || writer.free_frames() == 0;
        if ready {
            if let Some((start, reader)) = start.take() {
                *refused = !start(Sound::Feed {
                    reader,
                    duration_ms,
                });
            }
        }
    };
    let mut sink = |block: &[f32]| -> Flow {
        loudness.push(block);
        let mut rest = block;
        loop {
            let written = writer.push(rest);
            rest = &rest[written * CHANNELS..];
            hand_over(&writer, &mut refused, false);
            if refused || writer.is_abandoned() {
                return Flow::Stop;
            }
            if rest.len() < CHANNELS {
                return Flow::More;
            }
            thread::sleep(ROOM_POLL);
        }
    };
    let ended = decode_stream(source, &mut sink);
    let end = match ended {
        Ok(end) => end,
        Err(error) => {
            drop(sink);
            // What was decoded before a broken stream still plays.
            if writer.buffered_frames() > 0 {
                hand_over(&writer, &mut refused, true);
                writer.finish();
                return Ok(Played {
                    started: !refused,
                    loudness: None,
                    whole: false,
                });
            }
            return Err(PlayFailure::Decode(error));
        }
    };
    drop(sink);
    // A sound shorter than the start goes now.
    hand_over(&writer, &mut refused, true);
    writer.finish();
    let whole = !end.stopped && !refused;
    Ok(Played {
        started: !refused,
        loudness: if whole { loudness.value() } else { None },
        whole,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use lc_audio::decode::decode_bytes;
    use lc_audio::feed::{FeedReader, Next};
    use lc_audio::loudness::mic_loudness;

    use super::*;

    /// A real board file: the decoder's own fixture (a 440 Hz tone, MP3).
    fn fixture() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/lc-audio/tests/fixtures/tone-440-mono-44k1.mp3"
        ))
        .unwrap()
    }

    /// Plays `bytes` and drains the feed like the engine would, on another
    /// thread; returns how it went and every frame played.
    fn play_all(bytes: Vec<u8>) -> (Played, Vec<f32>, usize) {
        let peak = Arc::new(Mutex::new(0usize));
        let (sender, receiver) = std::sync::mpsc::channel::<FeedReader>();
        let peak_seen = Arc::clone(&peak);
        let drainer = thread::spawn(move || {
            let mut reader = receiver.recv().unwrap();
            let mut out = Vec::new();
            loop {
                let available = reader.available_frames();
                let mut peak = peak_seen.lock().unwrap();
                *peak = (*peak).max(available);
                drop(peak);
                match reader.pull() {
                    Next::Frame(frame) => out.extend_from_slice(&frame),
                    Next::Wait => thread::sleep(Duration::from_millis(1)),
                    Next::End => return out,
                }
            }
        });
        let played = play(Box::new(Cursor::new(bytes)), 0, |sound| {
            let Sound::Feed { reader, .. } = sound else {
                panic!("a stream plays a feed");
            };
            sender.send(reader).is_ok()
        })
        .unwrap();
        let out = drainer.join().unwrap();
        let peak = *peak.lock().unwrap();
        (played, out, peak)
    }

    #[test]
    fn a_streamed_sound_plays_what_the_whole_decoding_gives() {
        let whole = decode_bytes(fixture()).unwrap();
        let (played, out, _) = play_all(fixture());
        assert!(played.started && played.whole, "{played:?}");
        assert_eq!(out.len(), whole.samples().len());
        let worst = out
            .iter()
            .zip(whole.samples())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-6, "largest difference {worst}");
    }

    #[test]
    fn a_streamed_sound_is_measured_like_a_whole_one() {
        let whole = decode_bytes(fixture()).unwrap();
        let (played, _, _) = play_all(fixture());
        let expected = mic_loudness(&whole).unwrap();
        let measured = played.loudness.unwrap();
        assert!(
            (measured - expected).abs() < 0.01,
            "{measured} vs {expected}"
        );
    }

    #[test]
    fn the_feed_never_holds_more_than_its_frames() {
        let (_, out, peak) = play_all(fixture());
        assert!(
            out.len() / CHANNELS > FEED_FRAMES,
            "the fixture outlasts the feed"
        );
        assert!(peak <= FEED_FRAMES, "{peak} frames held");
    }

    #[test]
    fn a_sound_let_go_stops_the_decoding() {
        let reads = Arc::new(Mutex::new(0usize));
        struct Counting(Cursor<Vec<u8>>, Arc<Mutex<usize>>);
        impl Read for Counting {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let read = self.0.read(buf)?;
                *self.1.lock().unwrap() += read;
                Ok(read)
            }
        }
        impl Seek for Counting {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }
        impl MediaSource for Counting {
            fn is_seekable(&self) -> bool {
                false
            }
            fn byte_len(&self) -> Option<u64> {
                None
            }
        }
        let bytes = fixture();
        let total = bytes.len();
        // The engine takes the sound and lets it go at once (a stop).
        let played = play(
            Box::new(Counting(Cursor::new(bytes), Arc::clone(&reads))),
            0,
            |sound| {
                drop(sound);
                true
            },
        )
        .unwrap();
        assert!(played.started && !played.whole, "{played:?}");
        assert_eq!(played.loudness, None);
        let read = *reads.lock().unwrap();
        assert!(read < total, "{read} of {total} bytes read");
    }

    #[test]
    fn a_refused_sound_is_not_decoded_further() {
        let played = play(Box::new(Cursor::new(fixture())), 0, |_| false).unwrap();
        assert!(!played.started && !played.whole);
    }

    #[test]
    fn a_sound_shorter_than_the_start_plays_once_whole() {
        // The start of the fixture: a few MP3 frames, under 100 ms.
        let bytes = fixture();
        let short = (1..bytes.len())
            .map(|len| bytes[..len].to_vec())
            .find(|prefix| decode_bytes(prefix.clone()).is_ok_and(|clip| clip.frames() > 0))
            .expect("no prefix of the fixture decodes");
        let whole = decode_bytes(short.clone()).unwrap();
        assert!(whole.frames() < START_FRAMES, "{} frames", whole.frames());
        let (played, out, _) = play_all(short);
        assert!(played.started && played.whole, "{played:?}");
        assert_eq!(out.len(), whole.samples().len());
    }

    #[test]
    fn a_file_that_is_no_sound_says_so() {
        let failure = play(Box::new(Cursor::new(b"not a sound".to_vec())), 0, |_| true);
        assert_eq!(failure, Err(PlayFailure::Decode(DecodeError::Unsupported)));
    }

    /// How the test server answers one request.
    #[derive(Clone, Copy)]
    enum Serve {
        /// The whole file, `Range` honoured (`Accept-Ranges: bytes`).
        Ranges,
        /// Like `Ranges`, but the first answer stops halfway through its
        /// body and closes the connection.
        RangesCutOnce,
        /// The whole file whatever is asked, no `Accept-Ranges`.
        NoRanges,
        /// `200` with the whole file even to a `Range` request, though it
        /// says it takes ranges.
        IgnoresRanges,
        /// A refusal with this status.
        Refuse(u16),
    }

    /// A one-thread HTTP server for `body`: one connection per request.
    /// Returns its URL and the `Range` header of each request (`None`
    /// without one).
    fn serve(body: Vec<u8>, mode: Serve) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ranges);
        thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let from = value.trim().trim_end_matches('-').parse::<usize>().unwrap();
                        range = Some(from);
                    }
                }
                seen.lock()
                    .unwrap()
                    .push(range.map(|from| format!("bytes={from}-")));
                let total = body.len();
                let (head, part): (String, &[u8]) = match (mode, range) {
                    (Serve::Refuse(status), _) => (
                        format!("HTTP/1.1 {status} No\r\ncontent-length: 0\r\n"),
                        &[][..],
                    ),
                    (Serve::NoRanges, _) | (Serve::IgnoresRanges, None) | (Serve::IgnoresRanges, Some(_)) => {
                        let ranges = if matches!(mode, Serve::IgnoresRanges) {
                            "accept-ranges: bytes\r\n"
                        } else {
                            ""
                        };
                        (
                            format!("HTTP/1.1 200 OK\r\n{ranges}content-length: {total}\r\n"),
                            &body[..],
                        )
                    }
                    (Serve::Ranges | Serve::RangesCutOnce, None) => (
                        format!("HTTP/1.1 200 OK\r\naccept-ranges: bytes\r\ncontent-length: {total}\r\n"),
                        &body[..],
                    ),
                    (Serve::Ranges | Serve::RangesCutOnce, Some(from)) => (
                        format!(
                            "HTTP/1.1 206 Partial Content\r\naccept-ranges: bytes\r\ncontent-range: bytes {from}-{}/{total}\r\ncontent-length: {}\r\n",
                            total - 1,
                            total - from
                        ),
                        &body[from..],
                    ),
                };
                let cut = matches!(mode, Serve::RangesCutOnce) && index == 0;
                let sent = if cut { &part[..part.len() / 2] } else { part };
                let response =
                    [format!("{head}connection: close\r\n\r\n").as_bytes(), sent].concat();
                drop(stream.write_all(&response));
                drop(stream.flush());
            }
        });
        (format!("http://{address}/sound"), ranges)
    }

    fn client() -> Client {
        Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    fn read_all(source: &mut HttpSource) -> Vec<u8> {
        let mut out = Vec::new();
        source.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn a_file_is_read_as_it_comes() {
        let body = fixture();
        let (url, requests) = serve(body.clone(), Serve::NoRanges);
        let mut source = HttpSource::open(&client(), &url).unwrap();
        assert!(!source.is_seekable());
        assert_eq!(read_all(&mut source), body);
        assert_eq!(*requests.lock().unwrap(), [None]);
    }

    #[test]
    fn a_dropped_connection_goes_on_where_it_stopped() {
        let body = fixture();
        let (url, requests) = serve(body.clone(), Serve::RangesCutOnce);
        let mut source = HttpSource::open(&client(), &url).unwrap();
        assert!(source.is_seekable());
        assert_eq!(source.byte_len(), Some(body.len() as u64));
        assert_eq!(read_all(&mut source), body);
        let half = body.len() / 2;
        assert_eq!(
            *requests.lock().unwrap(),
            [None, Some(format!("bytes={half}-"))]
        );
    }

    #[test]
    fn a_far_seek_asks_for_a_range_and_a_short_one_reads_through() {
        let body = fixture();
        let (url, requests) = serve(body.clone(), Serve::Ranges);
        let mut source = HttpSource::open(&client(), &url).unwrap();
        // Short: read and dropped on the same connection.
        assert_eq!(source.seek(SeekFrom::Start(100)).unwrap(), 100);
        let mut byte = [0u8; 1];
        source.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], body[100]);
        assert_eq!(requests.lock().unwrap().len(), 1);
        // Backwards: another request from there.
        assert_eq!(source.seek(SeekFrom::Start(10)).unwrap(), 10);
        source.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], body[10]);
        assert_eq!(
            *requests.lock().unwrap(),
            [None, Some("bytes=10-".to_owned())]
        );
    }

    #[test]
    fn a_server_that_ignores_the_range_is_not_read_again_from_its_start() {
        let body = fixture();
        let (url, requests) = serve(body, Serve::IgnoresRanges);
        let mut source = HttpSource::open(&client(), &url).unwrap();
        let mut start = [0u8; 64];
        source.read_exact(&mut start).unwrap();
        // Its answer to `bytes=0-`… would be the file from its start
        // whatever was asked: refused rather than read as the wrong bytes.
        assert!(source.seek(SeekFrom::Start(1)).is_err());
        assert_eq!(
            *requests.lock().unwrap(),
            [None, Some("bytes=1-".to_owned())]
        );
    }

    #[test]
    fn a_refused_signature_is_told_apart() {
        for (status, expected) in [
            (403, FetchError::Expired),
            (404, FetchError::Gone),
            (500, FetchError::Http(500)),
        ] {
            let (url, _) = serve(Vec::new(), Serve::Refuse(status));
            assert_eq!(HttpSource::open(&client(), &url).unwrap_err(), expected);
        }
        assert_eq!(
            HttpSource::open(&client(), "file:///etc/passwd").unwrap_err(),
            FetchError::Invalid
        );
    }

    #[test]
    fn a_sound_streamed_over_http_plays_whole() {
        let body = fixture();
        let (url, _) = serve(body.clone(), Serve::RangesCutOnce);
        let whole = decode_bytes(body).unwrap();
        let source = HttpSource::open(&client(), &url).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel::<FeedReader>();
        let drainer = thread::spawn(move || {
            let mut reader = receiver.recv().unwrap();
            let mut frames = 0usize;
            loop {
                match reader.pull() {
                    Next::Frame(_) => frames += 1,
                    Next::Wait => thread::sleep(Duration::from_millis(1)),
                    Next::End => return frames,
                }
            }
        });
        let played = play(Box::new(source), 0, |sound| match sound {
            Sound::Feed { reader, .. } => sender.send(reader).is_ok(),
            Sound::Clip(_) => false,
        })
        .unwrap();
        assert!(played.whole, "{played:?}");
        assert_eq!(drainer.join().unwrap(), whole.frames());
    }

    #[test]
    fn a_video_sound_track_sent_as_adts_plays_whole_without_a_seek() {
        // What `…/media/{assetId}/audio` sends for a video: its AAC track
        // copied as ADTS, as it comes, no `Content-Length`, no ranges.
        let body = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/lc-audio/tests/fixtures/tone-440L-1000R-48k.aac"
        ))
        .unwrap();
        let (url, requests) = serve(body.clone(), Serve::NoRanges);
        let whole = decode_bytes(body).unwrap();
        let source = HttpSource::open(&client(), &url).unwrap();
        assert!(!source.is_seekable());
        let (sender, receiver) = std::sync::mpsc::channel::<FeedReader>();
        let drainer = thread::spawn(move || {
            let mut reader = receiver.recv().unwrap();
            let mut samples = Vec::new();
            loop {
                match reader.pull() {
                    Next::Frame(frame) => samples.extend(frame),
                    Next::Wait => thread::sleep(Duration::from_millis(1)),
                    Next::End => return samples,
                }
            }
        });
        let played = play(Box::new(source), 0, |sound| match sound {
            Sound::Feed { reader, .. } => sender.send(reader).is_ok(),
            Sound::Clip(_) => false,
        })
        .unwrap();
        assert!(played.whole, "{played:?}");
        let samples = drainer.join().unwrap();
        assert_eq!(samples.len(), whole.samples().len());
        assert!(samples
            .iter()
            .zip(whole.samples())
            .all(|(streamed, decoded)| (streamed - decoded).abs() < 1e-6));
        assert_eq!(
            *requests.lock().unwrap(),
            [None],
            "read once, from its start"
        );
    }

    #[test]
    fn the_fetch_errors_keep_their_codes() {
        assert_eq!(status_error(StatusCode::FORBIDDEN), FetchError::Expired);
        assert_eq!(status_error(StatusCode::UNAUTHORIZED), FetchError::Expired);
        assert_eq!(status_error(StatusCode::NOT_FOUND), FetchError::Gone);
        assert_eq!(status_error(StatusCode::GONE), FetchError::Gone);
        assert_eq!(status_error(StatusCode::BAD_GATEWAY), FetchError::Http(502));
        assert_eq!(FetchError::Expired.code(), "expired");
        assert_eq!(FetchError::Http(502).code(), "http_502");
    }
}
