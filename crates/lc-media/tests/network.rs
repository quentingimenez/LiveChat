//! Tests d'intégration réseau et binaires externes (`yt-dlp`, `ffmpeg`).
//!
//! Tous les tests sont `#[ignore]` : ils nécessitent un accès Internet et/ou
//! les binaires installés sur la machine. Le nightly automatique n'exécute que
//! `normalizes_generated_sample_with_ffmpeg` ; les autres dépendent d'un
//! service externe (YouTube, TikTok, X, Tenor, Giphy, Imgur, test-videos.co.uk) et se lancent
//! à la demande, via `workflow_dispatch` avec `network_tests = true` ou avec :
//! `cargo test -p lc-media --test network -- --ignored --nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lc_media::{normalize_downloaded_media, MediaConfig, MediaKind, MediaPipeline};

#[tokio::test]
#[ignore = "nécessite un accès réseau + yt-dlp + ffmpeg"]
async fn ingests_youtube_source_end_to_end() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    config.download.max_size_bytes = 64 * 1024 * 1024;
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
        .await
        .unwrap();
    assert_eq!(media.normalized.kind, MediaKind::Video);
    assert!(media.normalized.storage_path.exists());
    assert!(media.normalized.size_bytes > 1024);
    assert_eq!(media.source.source_kind, lc_media::SourceKind::YouTube);
}

#[tokio::test]
#[ignore = "nécessite un accès réseau (benchmark manuel du premier octet)"]
async fn progressive_stream_delivers_its_first_bytes_in_under_one_second() {
    // Mesure de plancher du chemin direct : connexion + analyse de l'en-tête
    // MP4 + premiers octets servables. C'est cette durée qui sépare l'envoi du
    // lien de l'affichage overlay (la suite du fichier arrive en tâche de fond).
    // test-videos.co.uk expose un MP4 faststart (moov avant mdat) : éligible.
    let temp = tempfile::TempDir::new().unwrap();
    let config = MediaConfig::default();
    let url =
        "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h264/360/Big_Buck_Bunny_360_10s_5MB.mp4";
    let started = std::time::Instant::now();
    let stream = lc_media::stream::ProgressiveStream::open(&config, url, temp.path())
        .await
        .unwrap();
    let head = stream.head();
    assert!(
        head.content_type.starts_with("video/mp4"),
        "type inattendu : {}",
        head.content_type
    );
    assert!(
        head.duration_cs
            .is_some_and(|duration_cs| duration_cs > 900),
        "durée mvhd absente : {:?}",
        head.duration_cs
    );
    let first = stream.read_at(0, 64 * 1024).await.unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "flux progressif : {} premiers octets en {} ms",
        first.len(),
        elapsed.as_millis()
    );
    assert!(
        elapsed.as_millis() < 1000,
        "premier affichage trop lent : {} ms",
        elapsed.as_millis()
    );
    stream.abort();
}

#[tokio::test]
#[ignore = "nécessite un accès réseau + yt-dlp"]
async fn resolves_tweet_card() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://x.com/livechat/status/1700000000000000001")
        .await;
    // Le tweet de test n'existe pas forcément : on vérifie surtout que le
    // pipeline classe l'échec au lieu de paniquer.
    match media {
        Ok(media) => {
            assert!(media.resolved.is_some());
            assert!(media.normalized.storage_path.exists());
        }
        Err(error) => {
            assert!(matches!(
                error.code(),
                lc_media::MediaErrorCode::MediaNotFound
                    | lc_media::MediaErrorCode::PrivateOrAuthRequired
                    | lc_media::MediaErrorCode::DownloadFailed
                    | lc_media::MediaErrorCode::InvalidMedia
            ));
        }
    }
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_photo_tweet_as_a_card_image() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://x.com/i/status/2122725457946718290")
        .await
        .unwrap();
    // Un tweet avec photo garde l'habillage façon X : la carte PNG contient
    // l'en-tête, le texte et la photo, pas seulement la photo brute.
    assert_eq!(media.normalized.kind, MediaKind::Image);
    assert_eq!(media.normalized.mime, "image/png");
    assert!(media.normalized.storage_path.exists());
    let bytes = std::fs::read(&media.normalized.storage_path).unwrap();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "pas une carte PNG");
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert!(
        height > 600,
        "la carte ne contient pas la photo du tweet : {height} px de haut"
    );
}

#[tokio::test]
#[ignore = "nécessite un accès réseau + ffmpeg"]
async fn ingests_a_video_tweet_as_a_card_video() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://x.com/elonmusk/status/1585341984679469056")
        .await
        .unwrap();
    // La vidéo du tweet est incrustée dans la carte (en-tête, texte, date) :
    // le média joué est un MP4 1080 de large et non la vidéo brute 1920×1080.
    assert_eq!(media.normalized.kind, MediaKind::Video);
    assert_eq!(media.normalized.mime, "video/mp4");
    assert_eq!(media.normalized.width, Some(1080));
    assert!(media.normalized.height.is_some_and(|height| height > 600));
    assert!(media.normalized.storage_path.exists());
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_text_tweet_as_a_card_image() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://x.com/jack/status/20")
        .await
        .unwrap();
    assert_eq!(media.normalized.kind, MediaKind::Image);
    assert!(media.normalized.storage_path.exists());
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_a_quoted_tweet_as_a_card_image() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://x.com/jspjspbref/status/2122727570772811781")
        .await
        .unwrap();
    // Le tweet parent n'a pas de média propre : la carte doit intégrer le
    // tweet cité (auteur, texte et photo), donc être plus haute qu'une carte
    // de texte seule.
    assert_eq!(media.normalized.kind, MediaKind::Image);
    assert!(media.normalized.storage_path.exists());
    assert_eq!(
        media
            .resolved
            .as_ref()
            .and_then(|resolved| resolved.title.as_deref()),
        Some("essaie de reclipser ta portière")
    );
    let bytes = std::fs::read(&media.normalized.storage_path).unwrap();
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert!(
        height > 600,
        "la carte ne contient pas le tweet cité : {height} px de haut"
    );
}

#[tokio::test]
#[ignore = "nécessite ffmpeg/ffprobe installés"]
async fn normalizes_generated_sample_with_ffmpeg() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = MediaConfig::default();
    let source = temp.path().join("sample.mp4");
    let status = std::process::Command::new(&config.tools.ffmpeg)
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=10",
            "-t",
            "1",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg n'est pas disponible");
    let output_base = temp.path().join("out").join("hash");
    let normalized = normalize_downloaded_media(&source, Some("video/mp4"), &output_base, &config)
        .await
        .unwrap();
    assert_eq!(normalized.kind, MediaKind::Video);
    assert!(normalized.storage_path.exists());
    assert!(normalized.duration_sec.unwrap_or_default() > 0);
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn resolves_tiktok_page_online() {
    let config = MediaConfig::default();
    let source = lc_media::source::resolve_source(
        &config,
        "https://www.tiktok.com/@tiktok/video/7300000000000000000",
    )
    .await;
    assert!(source.is_ok());
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn downloads_public_tiktok_video_from_cdn() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = MediaConfig::default();
    let source = lc_media::source::resolve_source(
        &config,
        "https://www.tiktok.com/@tiktok/video/7106594312292453675",
    )
    .await
    .unwrap()
    .unwrap();
    let download = lc_media::download::download_tiktok(&source, &config, temp.path())
        .await
        .unwrap();
    assert_eq!(download.kind, Some(MediaKind::Video));
    assert!(download.size_bytes > 10 * 1024);
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn downloads_a_second_public_tiktok_video_from_cdn() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = MediaConfig::default();
    let source = lc_media::source::resolve_source(
        &config,
        "https://www.tiktok.com/@tiktok/video/7532540099460893983",
    )
    .await
    .unwrap()
    .unwrap();
    let download = lc_media::download::download_tiktok(&source, &config, temp.path())
        .await
        .unwrap();
    assert_eq!(download.kind, Some(MediaKind::Video));
    assert!(download.size_bytes > 10 * 1024);
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_a_tenor_page_end_to_end() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url(
            "https://tenor.com/view/jonathan-drouin-drouin-halifax-mooseheads-nathan-mackinnon-natejo-gif-14852894162018749597",
        )
        .await
        .unwrap();
    assert_eq!(media.source.source_kind, lc_media::SourceKind::Tenor);
    assert_eq!(
        media.source.canonical_url,
        "https://tenor.com/view/14852894162018749597"
    );
    // Le MP4 Open Graph est préféré au GIF : le média sort en vidéo.
    assert_eq!(media.normalized.kind, MediaKind::Video);
    assert!(media.normalized.storage_path.exists());
    assert!(media.normalized.size_bytes > 10 * 1024);
    let resolved = media.resolved.as_ref().unwrap();
    assert!(
        resolved.media_url.as_deref().unwrap().ends_with(".mp4"),
        "le MP4 Open Graph doit être préféré au GIF : {:?}",
        resolved.media_url
    );
    assert_eq!(
        resolved.title.as_deref(),
        Some("Jonathan Drouin Halifax Mooseheads")
    );
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_a_giphy_page_end_to_end() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://giphy.com/gifs/will-smith-men-in-black-R7m04yMaGWVeE")
        .await
        .unwrap();
    // La page Giphy est du HTML : le média vient de son `og:video`.
    assert_eq!(media.source.source_kind, lc_media::SourceKind::DirectMedia);
    assert_eq!(media.normalized.kind, MediaKind::Video);
    assert!(media.normalized.storage_path.exists());
    assert_eq!(
        media.download.title.as_deref(),
        Some("Will Smith Mib"),
        "le titre Open Graph doit être nettoyé"
    );
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_an_imgur_page_end_to_end() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://imgur.com/gallery/V9O1C74")
        .await
        .unwrap();
    // Imgur n'expose pas de `og:title` mais un `twitter:title`, et son
    // `og:video` est un MP4 direct.
    assert_eq!(media.normalized.kind, MediaKind::Video);
    assert!(media.normalized.storage_path.exists());
    assert!(media.download.title.is_some());
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn ingests_a_direct_image_without_a_file_extension() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url(
            "https://imgs.search.brave.com/Yhv2vfS8HbFKXPdkOfZxw4jSu0MMkYGqLKymxhx3p1Q/rs:fit:860:0:0:0/g:ce/aHR0cHM6Ly9pLnBp/bmltZy5jb20vb3Jp/Z2luYWxzLzE2LzU2/LzhhLzE2NTY4YTVl/Mzg1YjYyNmMzNDg4/ZTVmNmYzNGU2NmRh/LmpwZw",
        )
        .await
        .unwrap();
    // L'URL de proxy Brave n'a pas d'extension : le média doit être reconnu
    // d'après le `Content-Type` de la réponse, pas d'après le chemin.
    println!(
        "Brave image: kind={:?}, mime={:?}, size={} octets, dimensions={}x{}",
        media.normalized.kind,
        media.download.mime,
        media.download.size_bytes,
        media.normalized.width.unwrap_or(0),
        media.normalized.height.unwrap_or(0)
    );
    assert_eq!(media.source.source_kind, lc_media::SourceKind::DirectMedia);
    assert_eq!(media.normalized.kind, MediaKind::Image);
    assert_eq!(media.download.mime.as_deref(), Some("image/jpeg"));
    assert!(media.download.size_bytes > 0);
    assert!(media.normalized.storage_path.exists());
}

#[tokio::test]
#[ignore = "nécessite un accès réseau + yt-dlp"]
async fn ingests_a_page_without_open_graph_through_the_ytdlp_fallback() {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    let pipeline = MediaPipeline::new(config).unwrap();
    let media = pipeline
        .ingest_url("https://www.dailymotion.com/video/xbyyybi")
        .await
        .unwrap();
    // Dailymotion ne publie aucune balise Open Graph : le média ne peut venir
    // que du repli `yt-dlp`.
    assert_eq!(media.normalized.kind, MediaKind::Video);
    assert!(media.normalized.storage_path.exists());
    assert_eq!(media.source.source_kind, lc_media::SourceKind::DirectMedia);
    assert!(media.download.title.is_some());
}

#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn downloads_tiktok_photo_post_with_audio() {
    let temp = tempfile::TempDir::new().unwrap();
    let config = MediaConfig::default();
    let source = lc_media::source::resolve_source(
        &config,
        "https://www.tiktok.com/@nightshade.sisters/photo/7437832857160109345",
    )
    .await
    .unwrap()
    .unwrap();
    let download = lc_media::download::download_tiktok(&source, &config, temp.path())
        .await
        .unwrap();
    assert_eq!(download.kind, Some(MediaKind::Video));
    assert!(download.size_bytes > 10 * 1024);
}

/// Ce que protège ce test : une URL directe annoncée `Accept-Ranges: bytes` est
/// réellement récupérée en segments parallèles, concaténés dans l'ordre et
/// complets. Le journal `INFO` « segments parallèles » prouve que le découpage
/// a servi : un repli séquentiel passerait aussi la vérification de taille.
#[tokio::test]
#[ignore = "nécessite un accès réseau"]
async fn downloads_a_multi_segment_file_when_the_server_supports_ranges() {
    static CAPTURED: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
    static ONCE: std::sync::Once = std::sync::Once::new();

    struct CapturedLog;

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            CAPTURED.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            CapturedLog
        }
    }

    ONCE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturedLog)
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
    CAPTURED.lock().unwrap().clear();

    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    config.download.parallel_connections = 4;

    let downloaded = lc_media::download_http(
        &config,
        "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h264/360/Big_Buck_Bunny_360_10s_5MB.mp4",
        temp.path(),
        &[],
    )
    .await
    .unwrap();

    assert!(
        downloaded.size_bytes > 4 * 1024 * 1024,
        "taille inattendue : {} octets",
        downloaded.size_bytes
    );
    assert_eq!(
        std::fs::metadata(&downloaded.path).unwrap().len(),
        downloaded.size_bytes
    );
    let head = std::fs::read(&downloaded.path).unwrap();
    assert_eq!(&head[4..8], b"ftyp", "segments concaténés hors ordre");
    let log = String::from_utf8(CAPTURED.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("téléchargement : segments parallèles"),
        "{log}"
    );
}

// ---------------------------------------------------------------------------
// Benchmark de latence : envoi du lien → média prêt (et premier octet pour le
// flux progressif). Ignoré par défaut ; lancé à la main :
// `cargo test -p lc-media --test network -- --ignored --nocapture reports_latency_for_sample_sources`
// ---------------------------------------------------------------------------

/// Journal en mémoire des événements `INFO` du pipeline.
#[derive(Clone, Default)]
struct LatencyCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LatencyCapture {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LatencyCapture {
    type Writer = LatencyCapture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LatencyCapture {
    fn take(&self) -> String {
        let mut sink = self.0.lock().unwrap();
        let text = String::from_utf8_lossy(&sink).into_owned();
        sink.clear();
        text
    }
}

/// Lit `champ=123` dans les journaux capturés.
fn stage_ms(logs: &str, field: &str) -> Option<u128> {
    let key = format!("{field}=");
    let start = logs.find(&key)? + key.len();
    let digits: String = logs[start..]
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// yt-dlp fourni par l'environnement de test (absent du PATH).
fn ytdlp_binary() -> std::path::PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let candidate = std::path::PathBuf::from(local)
            .join("Temp")
            .join("yt-dlp.exe");
        if candidate.exists() {
            return candidate;
        }
    }
    std::path::PathBuf::from("yt-dlp")
}

/// Cookie YouTube pour le benchmark (`BENCH_YOUTUBE_COOKIE` prioritaire), au
/// format du produit : `name=value; name2=value2`.
fn youtube_cookie() -> Option<String> {
    std::env::var("BENCH_YOUTUBE_COOKIE")
        .or_else(|_| std::env::var("YOUTUBE_COOKIE"))
        .ok()
        .filter(|value| !value.trim().is_empty())
}

async fn bench_one(capture: &LatencyCapture, label: &str, url: &str, first_bytes_ms: Option<u128>) {
    let temp = tempfile::TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = temp.path().join("media");
    config.download.max_size_bytes = 4 * 1024 * 1024 * 1024;
    config.tools.ytdlp = ytdlp_binary();
    config.tools.youtube_cookie = youtube_cookie();
    let pipeline = MediaPipeline::new(config).unwrap();
    capture.take();
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(300),
        pipeline.ingest_url(url),
    )
    .await;
    let wall_ms = started.elapsed().as_millis();
    let logs = capture.take();
    let resolve = stage_ms(&logs, "resolve_ms");
    let download = stage_ms(&logs, "download_ms");
    let normalize = stage_ms(&logs, "normalize_ms");
    match outcome {
        Ok(Ok(media)) => eprintln!(
            "BENCH|{label}|premier_octet={}|resolve_ms={:?}|download_ms={:?}|normalize_ms={:?}|wall_ms={wall_ms}|octets={}|kind={:?}",
            first_bytes_ms.map_or_else(|| "-".to_owned(), |ms| format!("{ms} ms")),
            resolve,
            download,
            normalize,
            media.normalized.size_bytes,
            media.normalized.kind
        ),
        Ok(Err(error)) => eprintln!(
            "BENCH|{label}|premier_octet={}|échec={:?}|wall_ms={wall_ms}",
            first_bytes_ms.map_or_else(|| "-".to_owned(), |ms| format!("{ms} ms")),
            error.code()
        ),
        Err(_) => eprintln!("BENCH|{label}|délai de 300 s dépassé"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark manuel : réseau + yt-dlp + ffmpeg"]
async fn reports_latency_for_sample_sources() {
    let capture = LatencyCapture::default();
    let _subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .try_init();

    // Plancher du flux progressif : une URL directe faststart (moov avant mdat).
    let direct =
        "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h264/360/Big_Buck_Bunny_360_10s_5MB.mp4";
    let temp = tempfile::TempDir::new().unwrap();
    let config = MediaConfig::default();
    let started = std::time::Instant::now();
    let stream = lc_media::stream::ProgressiveStream::open(&config, direct, temp.path())
        .await
        .unwrap();
    let first = stream.read_at(0, 64 * 1024).await.unwrap();
    let first_bytes_ms = started.elapsed().as_millis();
    eprintln!(
        "BENCH|mp4 direct 5 Mo|premier_octet={first_bytes_ms} ms|octets_lus={}",
        first.len()
    );
    stream.abort();

    bench_one(
        &capture,
        "mp4 direct 5 Mo (ingestion complète)",
        direct,
        Some(first_bytes_ms),
    )
    .await;
    bench_one(
        &capture,
        "youtube court (10 s)",
        "https://www.youtube.com/watch?v=jNQXAC9IVRw",
        None,
    )
    .await;
    bench_one(
        &capture,
        "youtube long (60 min)",
        "https://www.youtube.com/watch?v=t7ogo3uobm0",
        None,
    )
    .await;
    bench_one(
        &capture,
        "tiktok court",
        "https://www.tiktok.com/@scout2015/video/6718335390845095173",
        None,
    )
    .await;
    bench_one(
        &capture,
        "x/twitter vidéo",
        "https://x.com/elonmusk/status/1585341984679469056",
        None,
    )
    .await;
}
