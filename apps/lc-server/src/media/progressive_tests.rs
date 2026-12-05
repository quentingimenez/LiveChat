//! Ce que protègent ces tests : le registre des flux progressifs rend la
//! source au serveur pendant la lecture (route média, trigger ws), sa durée
//! lue dans l'en-tête, la retire exactement une fois, ne rouvre jamais un
//! second flux pour la même source et ne laisse pas fuir un spool après un
//! échec. Sans ce contrat, un asset resterait `PROCESSING` sans flux, deux
//! lecteurs se partageraient un spool déjà fermé, ou la lecture serait coupée
//! par la normalisation.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use lc_db::{Db, DbConfig};
use lc_domain::{
    GuildId, MediaAsset, MediaAssetId, MediaBoardItemId, MediaKind, MediaStatus, SystemClock,
};
use lc_media::acquire::BorrowedFile;
use lc_media::card_overlay::CARD_DIR_PREFIX;
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::growing::{growing_file, GrowingWriter};
use lc_media::progressive_head::ProgressiveHead;
use lc_media::resolve::ResolvedMedia;
use lc_media::source::MediaSource;
use tempfile::TempDir;
use time::macros::utc_datetime;
use time::UtcDateTime;
use tokio::sync::Semaphore;

use super::assets;
use super::errors::MediaServiceError;
use super::normalizing::FfmpegProcesses;
use super::progressive::{
    NormalizingOpener, ProgressiveLimits, ProgressiveOpener, ProgressiveRegistry,
    ProgressiveSource, ProgressiveStart, WaitingItem, MAX_PROGRESSIVE_STREAMS,
    PROGRESSIVE_SPOOL_DIR,
};
use super::service::MediaService;

/// PNG 1×1 valide : la fin de flux le normalise sans ffmpeg.
pub(super) const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5, 0x1C, 0x0C,
    0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

fn guild() -> GuildId {
    GuildId::generate()
}

fn waiting(id: MediaBoardItemId) -> WaitingItem {
    WaitingItem { id, created: true }
}

fn test_now() -> UtcDateTime {
    utc_datetime!(2026-11-10 12:00:00)
}

/// Source en mémoire : sert `bytes` comme le ferait le spool, sans réseau.
struct FakeSource {
    head: ProgressiveHead,
    spool: PathBuf,
    bytes: Vec<u8>,
    aborted: Arc<AtomicBool>,
}

impl FakeSource {
    fn new(aborted: Arc<AtomicBool>, spool: PathBuf) -> Self {
        Self {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: Some(6),
                duration_cs: Some(4_200),
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
            spool,
            bytes: b"abcdef".to_vec(),
            aborted,
        }
    }
}

#[async_trait]
impl ProgressiveSource for FakeSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &std::path::Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn is_finished(&self) -> bool {
        true
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.bytes.len());
        let end = start.saturating_add(max).min(self.bytes.len());
        Ok(self.bytes[start..end].to_vec())
    }

    async fn finish(&self) -> MediaResult<u64> {
        Ok(self.bytes.len() as u64)
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        let _removed = std::fs::remove_file(&self.spool);
    }
}

/// Ce que l'opener de test a ouvert et ce qu'il doit rendre.
struct OpenerPlan {
    bytes: Vec<u8>,
    delay: Duration,
    gate: Option<Arc<Semaphore>>,
    duration_cs: Option<i64>,
    content_type: &'static str,
    opens: AtomicUsize,
    /// Files handed to the opener, for the uploads.
    files: Mutex<Vec<PathBuf>>,
    aborted: Mutex<Vec<Arc<AtomicBool>>>,
}

impl OpenerPlan {
    fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            delay: Duration::ZERO,
            gate: None,
            duration_cs: Some(4_200),
            content_type: "video/mp4",
            opens: AtomicUsize::new(0),
            files: Mutex::new(Vec::new()),
            aborted: Mutex::new(Vec::new()),
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn with_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.gate = Some(gate);
        self
    }

    fn with_duration_cs(mut self, duration_cs: Option<i64>) -> Self {
        self.duration_cs = duration_cs;
        self
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn aborted_flags(&self) -> Vec<Arc<AtomicBool>> {
        self.aborted.lock().unwrap().clone()
    }
}

struct FakeOpener {
    plan: Arc<OpenerPlan>,
}

#[async_trait]
impl ProgressiveOpener for FakeOpener {
    async fn open(
        &self,
        _config: &MediaConfig,
        _source: &MediaSource,
        _resolved: Option<&ResolvedMedia>,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let index = self.plan.opens.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.plan.gate {
            let _permit = gate.acquire().await.map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("porte d'ouverture fermée : {error}"),
                )
            })?;
        }
        if !self.plan.delay.is_zero() {
            tokio::time::sleep(self.plan.delay).await;
        }
        tokio::fs::create_dir_all(spool_dir)
            .await
            .map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("dossier spool : {error}"),
                )
            })?;
        let spool = spool_dir.join(format!("progressive-test-{index}.mp4"));
        tokio::fs::write(&spool, &self.plan.bytes)
            .await
            .map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("écriture spool : {error}"),
                )
            })?;
        let aborted = Arc::new(AtomicBool::new(false));
        self.plan.aborted.lock().unwrap().push(aborted.clone());
        let mut source = FakeSource::new(aborted, spool);
        source.head.duration_cs = self.plan.duration_cs;
        source.head.content_type = self.plan.content_type.to_owned();
        Ok(Arc::new(source))
    }

    async fn open_file(
        &self,
        config: &MediaConfig,
        input: BorrowedFile,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        self.plan
            .files
            .lock()
            .unwrap()
            .push(input.file.path().to_path_buf());
        let source = MediaSource::from_canonical("upload:file", "upload:file");
        self.open(config, &source, None, spool_dir).await
    }
}

/// Limites par défaut du [`MediaConfig`], comme en production.
fn default_limits() -> ProgressiveLimits {
    ProgressiveLimits::from_config(&MediaConfig::default())
}

/// Service média sur une base mémoire et un stockage temporaire.
async fn fixture(plan: Arc<OpenerPlan>) -> (TempDir, Arc<MediaService>, ProgressiveRegistry) {
    fixture_with_limits(plan, default_limits()).await
}

/// Même fixture, avec des limites de pipelines explicites.
async fn fixture_with_limits(
    plan: Arc<OpenerPlan>,
    limits: ProgressiveLimits,
) -> (TempDir, Arc<MediaService>, ProgressiveRegistry) {
    let dir = TempDir::new().unwrap();
    let mut config = MediaConfig::default();
    config.storage.directory = dir.path().join("media");
    std::fs::create_dir_all(&config.storage.directory).unwrap();
    let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
    let service = MediaService::new(config, db, Arc::new(SystemClock)).unwrap();
    let registry = ProgressiveRegistry::with_limits(Arc::new(FakeOpener { plan }), limits);
    (dir, Arc::new(service), registry)
}

#[tokio::test]
async fn registry_exposes_stream_duration_and_source() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    registry
        .insert_for_test(
            asset,
            guild(),
            Arc::new(FakeSource::new(
                Arc::new(AtomicBool::new(false)),
                PathBuf::from("progressive-test.mp4"),
            )),
            Some(4_200),
        )
        .await;

    assert_eq!(registry.len().await, 1);
    assert!(registry.is_active(&asset).await);
    assert_eq!(registry.duration_cs(&asset).await, Some(4_200));
    assert_eq!(
        registry.read_at(&asset, 1, 2).await.expect("flux présent"),
        Ok(b"bc".to_vec())
    );
}

/// La durée lue dans l'en-tête n'est publiée que si elle est strictement
/// positive : `Some(0)` resterait une barre de lecture fausse.
#[tokio::test]
async fn only_a_positive_header_duration_is_published() {
    let zero_plan = Arc::new(OpenerPlan::new(TINY_PNG).with_duration_cs(Some(0)));
    let (_zero_dir, zero_service, zero_registry) = fixture(zero_plan).await;
    let zero = zero_registry
        .start(
            &zero_service,
            "https://example.test/progressive-zero-duration.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("flux ouvert");
    let zero_asset = match zero {
        ProgressiveStart::Streaming { asset, .. } => asset,
        _ => panic!("flux attendu"),
    };
    assert_eq!(
        zero_registry.duration_cs(&zero_asset.id).await,
        None,
        "une durée nulle ne doit pas être publiée"
    );

    let known_plan = Arc::new(OpenerPlan::new(TINY_PNG).with_duration_cs(Some(1_234)));
    let (_known_dir, known_service, known_registry) = fixture(known_plan).await;
    let known = known_registry
        .start(
            &known_service,
            "https://example.test/progressive-known-duration.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("flux ouvert");
    let known_asset = match known {
        ProgressiveStart::Streaming { asset, .. } => asset,
        _ => panic!("flux attendu"),
    };
    assert_eq!(
        known_registry.duration_cs(&known_asset.id).await,
        Some(1_234)
    );
}

#[tokio::test]
async fn take_removes_the_stream_exactly_once() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    let guild = guild();
    registry
        .insert_for_test(
            asset,
            guild.clone(),
            Arc::new(FakeSource::new(
                Arc::new(AtomicBool::new(false)),
                PathBuf::from("progressive-test.mp4"),
            )),
            None,
        )
        .await;

    let taken = registry.take(&asset).await.expect("flux présent");
    assert_eq!(taken.waiters, vec![(guild, None)]);
    assert_eq!(
        taken.source.spool_path(),
        PathBuf::from("progressive-test.mp4")
    );
    assert!(!registry.is_active(&asset).await);
    assert!(registry.take(&asset).await.is_none());
    assert!(registry.read_at(&asset, 0, 4).await.is_none());
    assert_eq!(registry.len().await, 0);
}

#[tokio::test]
async fn close_aborts_the_source_and_forgets_the_stream() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    let aborted = Arc::new(AtomicBool::new(false));
    registry
        .insert_for_test(
            asset,
            guild(),
            Arc::new(FakeSource::new(
                aborted.clone(),
                PathBuf::from("progressive-test.mp4"),
            )),
            None,
        )
        .await;

    registry.close(&asset).await;

    assert!(aborted.load(Ordering::SeqCst));
    assert!(!registry.is_active(&asset).await);
    assert_eq!(registry.len().await, 0);
}

#[tokio::test]
async fn unknown_asset_has_no_stream() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();

    assert!(!registry.is_active(&asset).await);
    assert_eq!(registry.duration_cs(&asset).await, None);
    assert!(registry.source(&asset).await.is_none());
    assert!(registry.take(&asset).await.is_none());
}

/// B1 : la source terminée reste servie tant qu'un lecteur la tient, puis
/// seulement après le délai d'inactivité ; le spool est alors supprimé.
#[tokio::test]
async fn finished_stream_is_retired_after_the_last_reader_and_the_idle_delay() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    let aborted = Arc::new(AtomicBool::new(false));
    registry
        .insert_for_test(
            asset,
            guild(),
            Arc::new(FakeSource::new(
                aborted.clone(),
                PathBuf::from("progressive-test.mp4"),
            )),
            None,
        )
        .await;
    let held = registry.source(&asset).await.expect("flux présent");

    let idle = Duration::from_millis(120);
    let poll = Duration::from_millis(5);
    let retire = registry.retire_when_idle(&asset, idle, poll);
    tokio::pin!(retire);

    // Un lecteur tient encore le `Arc` : le délai écoulé ne suffit pas.
    let early = tokio::time::timeout(Duration::from_millis(250), &mut retire).await;
    assert!(early.is_err(), "retiré alors qu'un lecteur tient la source");
    assert!(!aborted.load(Ordering::SeqCst));
    assert!(registry.is_active(&asset).await);

    // Le lecteur part : le retrait suit le délai d'inactivité.
    drop(held);
    tokio::time::timeout(Duration::from_secs(2), &mut retire)
        .await
        .expect("retrait après le dernier lecteur");
    assert!(aborted.load(Ordering::SeqCst));
    assert!(!registry.is_active(&asset).await);
}

/// B1 : une lecture qui arrive pendant le délai repousse le retrait.
#[tokio::test]
async fn a_source_request_during_the_idle_delay_pushes_the_retirement_back() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    let aborted = Arc::new(AtomicBool::new(false));
    registry
        .insert_for_test(
            asset,
            guild(),
            Arc::new(FakeSource::new(
                aborted.clone(),
                PathBuf::from("progressive-test.mp4"),
            )),
            None,
        )
        .await;
    let idle = Duration::from_millis(800);
    let poll = Duration::from_millis(10);
    let retire = registry.retire_when_idle(&asset, idle, poll);
    tokio::pin!(retire);

    // Démarre le retrait, puis simule un Range qui arrive et repart avant
    // l'échéance : son accès remet le compteur à zéro.
    let started = tokio::time::timeout(Duration::from_millis(20), &mut retire).await;
    assert!(started.is_err());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let renewed = registry.source(&asset).await.expect("flux présent");
    drop(renewed);
    // Sans l'accès ci-dessus, le retrait aurait eu lieu à ~800 ms. Avec, il est
    // repoussé à ~1 320 ms : cette fenêtre doit encore le voir vivant.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let still_there = tokio::time::timeout(Duration::from_millis(100), &mut retire).await;
    assert!(still_there.is_err(), "le retrait n'a pas été repoussé");
    assert!(!aborted.load(Ordering::SeqCst));

    tokio::time::timeout(Duration::from_secs(2), &mut retire)
        .await
        .expect("retrait après le délai repoussé");
    assert!(aborted.load(Ordering::SeqCst));
    assert!(!registry.is_active(&asset).await);
}

/// B2 : deux `start` simultanés pour la même source ouvrent un seul flux ; le
/// second rejoint le premier et les deux items attendent la fin.
#[tokio::test]
async fn two_starts_for_the_same_source_open_one_stream_and_keep_both_waiters() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG).with_delay(Duration::from_millis(100)));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let url = "https://example.test/progressive-joined.mp4";
    let guild_a = guild();
    let guild_b = guild();

    let first = registry.start(&service, url, &guild_a, test_now());
    let second = registry.start(&service, url, &guild_b, test_now());
    let (first, second) = tokio::join!(first, second);
    let first = first.expect("premier flux");
    let second = second.expect("second start doit rejoindre le flux");

    let (asset_id, item_a, item_b) = match (&first, &second) {
        (ProgressiveStart::Streaming { asset, .. }, ProgressiveStart::Joined { asset: joined })
        | (ProgressiveStart::Joined { asset }, ProgressiveStart::Streaming { asset: joined, .. }) =>
        {
            assert_eq!(asset.id, joined.id);
            (
                asset.id,
                MediaBoardItemId::new_v4(),
                MediaBoardItemId::new_v4(),
            )
        }
        _ => panic!("un flux et un join attendus"),
    };
    assert_eq!(plan.opens(), 1, "un second flux a été ouvert");
    assert_eq!(registry.len().await, 1);

    assert!(
        registry
            .register_waiter(&asset_id, &guild_a, Some(waiting(item_a)))
            .await
    );
    assert!(
        registry
            .register_waiter(&asset_id, &guild_b, Some(waiting(item_b)))
            .await
    );
    let waiters = registry.finish_waiters(&asset_id).await;
    assert_eq!(waiters.len(), 2, "{waiters:?}");
    assert!(
        waiters.contains(&(guild_a, Some(waiting(item_a)))),
        "{waiters:?}"
    );
    assert!(
        waiters.contains(&(guild_b, Some(waiting(item_b)))),
        "{waiters:?}"
    );

    registry.close(&asset_id).await;
    assert!(plan.aborted_flags()[0].load(Ordering::SeqCst));
}

/// Giving a stream up and joining it exclude each other: the card of who joined
/// would go with the stream.
#[tokio::test]
async fn only_the_add_alone_on_its_stream_gives_it_up() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let url = "https://example.test/progressive-given-up.mp4";
    let started = registry.start(&service, url, &guild(), test_now()).await;
    let Ok(ProgressiveStart::Streaming { asset, .. }) = started else {
        panic!("a stream was expected");
    };
    let joined = registry.start(&service, url, &guild(), test_now()).await;
    assert!(matches!(joined, Ok(ProgressiveStart::Joined { .. })));
    let item = Some(waiting(MediaBoardItemId::new_v4()));

    assert!(!registry.give_up_if_alone(&asset.id).await);
    assert!(registry.register_waiter(&asset.id, &guild(), item).await);
    registry.close(&asset.id).await;
    assert!(registry.give_up_if_alone(&asset.id).await, "no stream");

    let alone = MediaAssetId::new_v4();
    let source = Arc::new(FakeSource::new(Arc::default(), PathBuf::new()));
    registry.insert_for_test(alone, guild(), source, None).await;
    assert!(registry.give_up_if_alone(&alone).await);
    assert!(!registry.register_waiter(&alone, &guild(), item).await);
}

/// A stream whose end is decided cannot be joined: its media is used if it is
/// ready, else the same link waits for the end and opens its own stream.
#[tokio::test]
async fn a_start_at_the_end_of_a_stream_waits_for_it() {
    for ready in [true, false] {
        let plan = Arc::new(OpenerPlan::new(TINY_PNG));
        let (_dir, service, registry) = fixture(plan.clone()).await;
        let registry = Arc::new(registry);
        let url = "https://example.test/progressive-ending.mp4";
        let started = registry.start(&service, url, &guild(), test_now()).await;
        let Ok(ProgressiveStart::Streaming { asset, .. }) = started else {
            panic!("a stream was expected");
        };
        assert!(registry.give_up_if_alone(&asset.id).await);
        let late = tokio::spawn({
            let (registry, service) = (Arc::clone(&registry), Arc::clone(&service));
            async move { registry.start(&service, url, &guild(), test_now()).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!late.is_finished(), "it joined a stream that ends");
        let status = if ready { "READY" } else { "FAILED" };
        sqlx::query("UPDATE media_assets SET status = ?")
            .bind(status)
            .execute(service.db().pool())
            .await
            .unwrap();
        if !ready {
            // The failed row alone is not the end: the stream is still there.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!late.is_finished(), "it did not wait for the end");
            registry.close(&asset.id).await;
        }
        let late = tokio::time::timeout(Duration::from_secs(5), late)
            .await
            .expect("it waits forever")
            .expect("task")
            .expect("start");
        assert_eq!(matches!(late, ProgressiveStart::Cached(_)), ready);
        assert_eq!(matches!(late, ProgressiveStart::Streaming { .. }), !ready);
        assert_eq!(plan.opens(), if ready { 1 } else { 2 });
    }
}

/// A stream that ended well stays as long as someone reads it: an add does not
/// wait for that when its media is gone or failed meanwhile.
#[tokio::test]
async fn a_start_does_not_wait_for_the_readers_of_an_ended_stream() {
    for gone in [true, false] {
        let plan = Arc::new(OpenerPlan::new(TINY_PNG));
        let (_dir, service, registry) = fixture(plan.clone()).await;
        let url = "https://example.test/progressive-read-on.mp4";
        let started = registry.start(&service, url, &guild(), test_now()).await;
        let Ok(ProgressiveStart::Streaming { asset, .. }) = started else {
            panic!("a stream was expected");
        };
        registry.finish_waiters(&asset.id).await;
        let query = if gone {
            "DELETE FROM media_assets"
        } else {
            "UPDATE media_assets SET status = 'FAILED'"
        };
        sqlx::query(query)
            .execute(service.db().pool())
            .await
            .unwrap();

        let wait = if gone { 2 } else { 10 };
        let refused = tokio::time::timeout(
            Duration::from_secs(wait),
            registry.start(&service, url, &guild(), test_now()),
        )
        .await
        .expect("it waits for the readers");
        assert!(refused.is_err());
        assert_eq!(plan.opens(), 1);
    }
}

/// L'item enregistré remplit le waiter de SA guilde, jamais celui d'une autre
/// guilde encore sans item (le `&&` du filtre est porteur).
#[tokio::test]
async fn register_waiter_fills_the_waiter_of_the_registered_guild() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let url = "https://example.test/progressive-two-guilds.mp4";
    let guild_a = guild();
    let guild_b = guild();

    let first = registry
        .start(&service, url, &guild_a, test_now())
        .await
        .expect("premier flux");
    let asset_id = match first {
        ProgressiveStart::Streaming { asset, .. } => asset.id,
        _ => panic!("flux attendu"),
    };
    let second = registry
        .start(&service, url, &guild_b, test_now())
        .await
        .expect("second start doit rejoindre le flux");
    assert!(matches!(second, ProgressiveStart::Joined { .. }));

    let item_b = MediaBoardItemId::new_v4();
    assert!(
        registry
            .register_waiter(&asset_id, &guild_b, Some(waiting(item_b)))
            .await
    );

    let waiters = registry.finish_waiters(&asset_id).await;
    assert_eq!(waiters.len(), 2, "{waiters:?}");
    assert!(waiters.contains(&(guild_a.clone(), None)), "{waiters:?}");
    assert!(
        waiters.contains(&(guild_b.clone(), Some(waiting(item_b)))),
        "l'item a rempli le waiter d'une autre guilde : {waiters:?}"
    );
}

/// B3 : une écriture d'asset qui échoue après l'ouverture coupe le flux et
/// rend la réservation.
#[tokio::test]
async fn failed_asset_write_aborts_the_stream_and_releases_the_reservation() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let url = "https://example.test/progressive-write-failure.mp4";
    sqlx::query(
        "CREATE TRIGGER fail_progressive_update \
           BEFORE UPDATE ON media_assets \
         BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .execute(service.db().pool())
    .await
    .unwrap();

    let error = registry
        .start(&service, url, &guild(), test_now())
        .await
        .err()
        .expect("l'écriture doit échouer");
    assert!(matches!(error, MediaServiceError::Database(_)), "{error:?}");
    assert_eq!(registry.len().await, 0);
    assert_eq!(registry.reserved_len().await, 0);
    assert_eq!(plan.opens(), 1);
    assert!(plan.aborted_flags()[0].load(Ordering::SeqCst));

    // La réservation est bien rendue : la même source peut repartir une fois
    // la ligne provisoire retirée et la panne simulée levée.
    sqlx::query("DROP TRIGGER fail_progressive_update")
        .execute(service.db().pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM media_assets")
        .execute(service.db().pool())
        .await
        .unwrap();
    let retried = registry
        .start(&service, url, &guild(), test_now())
        .await
        .expect("second essai");
    assert!(matches!(retried, ProgressiveStart::Streaming { .. }));
    assert_eq!(plan.opens(), 2);
}

/// B4 : la limite compte les réservations, pas seulement les entrées : un
/// 33e `start` est refusé avant même d'appeler l'opener.
#[tokio::test]
async fn the_stream_limit_counts_reservations_before_opening() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(OpenerPlan::new(TINY_PNG).with_gate(gate.clone()));
    // The hard-coded stream limit is what this test pins: give the pipeline
    // semaphore enough permits to let every reservation reach the opener.
    let limits = ProgressiveLimits {
        pipelines: Arc::new(Semaphore::new(MAX_PROGRESSIVE_STREAMS)),
        nvenc: Arc::new(Semaphore::new(3)),
    };
    let (_dir, service, registry) = fixture_with_limits(plan.clone(), limits).await;
    let registry = Arc::new(registry);

    let mut tasks = Vec::new();
    for index in 0..MAX_PROGRESSIVE_STREAMS {
        let registry = Arc::clone(&registry);
        let service = Arc::clone(&service);
        let guild = guild();
        let url = format!("https://example.test/progressive-limit-{index}.mp4");
        tasks.push(tokio::spawn(async move {
            registry.start(&service, &url, &guild, test_now()).await
        }));
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    while plan.opens() < MAX_PROGRESSIVE_STREAMS {
        assert!(
            Instant::now() < deadline,
            "les ouvertures réservées ne démarrent pas"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        registry.len().await,
        0,
        "aucune entrée n'est encore insérée"
    );

    let refused = tokio::time::timeout(
        Duration::from_secs(2),
        registry.start(
            &service,
            "https://example.test/progressive-limit-overflow.mp4",
            &guild(),
            test_now(),
        ),
    )
    .await
    .expect("le 33e start a attendu au lieu d'être refusé");
    assert!(refused.is_err(), "la limite des 32 flux doit refuser");
    assert_eq!(plan.opens(), MAX_PROGRESSIVE_STREAMS);

    gate.add_permits(MAX_PROGRESSIVE_STREAMS);
    for task in tasks {
        task.await.unwrap().expect("flux sous la limite");
    }
    assert_eq!(registry.len().await, MAX_PROGRESSIVE_STREAMS);
}

/// Une future `start` annulée pendant l'ouverture doit rendre sa réservation,
/// sans quoi la source resterait bloquée jusqu'au redémarrage.
#[tokio::test]
async fn cancelling_a_start_releases_its_reservation() {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(OpenerPlan::new(TINY_PNG).with_gate(gate));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let registry = Arc::new(registry);

    let task = {
        let registry = Arc::clone(&registry);
        let service = Arc::clone(&service);
        tokio::spawn(async move {
            registry
                .start(
                    &service,
                    "https://example.test/progressive-cancelled.mp4",
                    &guild(),
                    test_now(),
                )
                .await
        })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while plan.opens() < 1 {
        assert!(Instant::now() < deadline, "l'ouverture ne démarre pas");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(registry.reserved_len().await, 1);

    task.abort();
    let _joined = task.await;
    assert_eq!(registry.reserved_len().await, 0);
    assert_eq!(registry.len().await, 0);
}

/// B5 : une ingestion classique déjà `PROCESSING` pour la source interdit
/// l'ouverture d'un flux parallèle (l'appelant retombe sur le chemin classique).
#[tokio::test]
async fn a_classic_ingestion_in_progress_is_not_duplicated_by_a_stream() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let url = "https://example.test/progressive-classic-running.mp4";
    let source = MediaSource::from_raw(url).expect("source");
    assets::begin_processing(
        service.db(),
        &source,
        test_now(),
        assets::cache_ttl(service.config()),
    )
    .await
    .expect("ligne PROCESSING");

    let error = registry
        .start(&service, url, &guild(), test_now())
        .await
        .err()
        .expect("flux refusé pendant une ingestion classique");
    assert_eq!(plan.opens(), 0);
    assert_eq!(registry.reserved_len().await, 0);
    assert_eq!(
        registry.len().await,
        0,
        "le refus ne doit pas laisser d'entrée : {error:?}"
    );
}

/// A live page has no end to download: it is left to the live relay, and no
/// row is written for it.
#[tokio::test]
async fn a_live_page_is_never_streamed() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(Arc::clone(&plan)).await;
    for url in [
        "https://www.twitch.tv/some_streamer",
        "https://www.tiktok.com/@some.user/live",
    ] {
        let started = registry.start(&service, url, &guild(), test_now()).await;
        assert!(started.is_err(), "{url}");
    }
    assert_eq!(plan.opens.load(Ordering::SeqCst), 0);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_assets")
        .fetch_one(service.db().pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// A source without windows has one output: stopping it stops the source.
#[tokio::test]
async fn a_source_without_windows_has_one_output_and_no_title() {
    let dir = TempDir::new().unwrap();
    let aborted = Arc::new(AtomicBool::new(false));
    let source = FakeSource::new(aborted.clone(), dir.path().join("spool"));
    assert!(source.window(1).await.is_err());
    assert!(!aborted.load(Ordering::SeqCst));
    source.stop_output();
    assert!(aborted.load(Ordering::SeqCst));

    let opener = FakeOpener {
        plan: Arc::new(OpenerPlan::new(TINY_PNG)),
    };
    let link = MediaSource::from_raw("https://example.test/a.mp4").expect("source");
    assert_eq!(opener.title(&MediaConfig::default(), &link).await, None);
}

/// The address of a page only `yt-dlp` reads ends with a number, which is not a
/// title; the one of a file ends with its name.
#[tokio::test]
async fn the_address_of_a_page_is_not_its_title() {
    let config = MediaConfig::default();
    let opener = NormalizingOpener::new(Arc::new(FfmpegProcesses::default()));
    for (url, expected) in [
        ("https://vimeo.com/76979871", None),
        ("http://127.0.0.1/my-clip.mp4", Some("my clip")),
    ] {
        let source = MediaSource::from_raw(url).expect("source");
        let title = opener.title(&config, &source).await;
        assert_eq!(title.as_deref(), expected, "{url}");
    }
}

/// The row tells the overlay which player to build while the stream plays: an
/// audio link must not be announced as a video, whatever the row held before.
#[tokio::test]
async fn the_stream_decides_the_kind_and_type_of_its_row() {
    for (content_type, kind) in [
        ("audio/mpeg", lc_domain::MediaKind::Audio),
        ("video/mp4", lc_domain::MediaKind::Video),
    ] {
        let mut plan = OpenerPlan::new(TINY_PNG);
        plan.content_type = content_type;
        let (_dir, service, registry) = fixture(Arc::new(plan)).await;
        let url = "https://example.test/progressive-kind";
        let source = MediaSource::from_raw(url).expect("source");
        let ttl = assets::cache_ttl(service.config());
        assets::begin_processing(service.db(), &source, test_now(), ttl)
            .await
            .expect("old row");
        sqlx::query(
            "UPDATE media_assets SET kind = 'IMAGE', mime = 'image/png', status = 'FAILED'",
        )
        .execute(service.db().pool())
        .await
        .unwrap();

        let started = registry
            .start(&service, url, &guild(), test_now())
            .await
            .expect("stream");
        let ProgressiveStart::Streaming { asset, .. } = started else {
            panic!("a stream was expected");
        };
        assert_eq!(asset.kind, kind);
        assert_eq!(asset.mime, content_type);
        let taken = registry.take(&asset.id).await.expect("entry");
        assert_eq!(taken.kind, kind);
    }
}

/// Opening can take minutes: another ingestion may own the row meanwhile.
async fn row_changed_during_open(
    status: &str,
    has_file: bool,
) -> (
    Result<ProgressiveStart, MediaServiceError>,
    String,
    bool,
    usize,
) {
    let gate = Arc::new(Semaphore::new(0));
    let plan = Arc::new(OpenerPlan::new(TINY_PNG).with_gate(gate.clone()));
    let (dir, service, registry) = fixture(plan.clone()).await;
    let file = dir.path().join("kept.mp4");
    if has_file {
        std::fs::write(&file, b"kept").unwrap();
    }
    let url = "https://example.test/progressive-slow-open.mp4";
    let source = MediaSource::from_raw(url).expect("source");
    let guild = guild();
    let change = async {
        while plan.opens() < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let ttl = assets::cache_ttl(service.config());
        assets::begin_processing(service.db(), &source, test_now(), ttl)
            .await
            .expect("row of the other ingestion");
        sqlx::query("UPDATE media_assets SET status = ?, storage_path = ?")
            .bind(status)
            .bind(file.to_string_lossy().into_owned())
            .execute(service.db().pool())
            .await
            .unwrap();
        gate.add_permits(1);
    };
    let (started, ()) = tokio::join!(registry.start(&service, url, &guild, test_now()), change);
    let row: String = sqlx::query_scalar("SELECT status FROM media_assets")
        .fetch_one(service.db().pool())
        .await
        .unwrap();
    let aborted = plan.aborted_flags()[0].load(Ordering::SeqCst);
    let entries = registry.len().await;
    (started, row, aborted, entries)
}

#[tokio::test]
async fn a_row_made_ready_during_a_slow_open_is_kept() {
    let (started, row, aborted, entries) = row_changed_during_open("READY", true).await;
    assert!(matches!(started, Ok(ProgressiveStart::Cached(_))));
    assert_eq!(row, "READY", "a ready asset went back to processing");
    assert!(aborted, "the useless stream kept running");
    assert_eq!(entries, 0);
}

/// A row whose file is gone cannot be played: the stream replaces it.
#[tokio::test]
async fn a_ready_row_without_its_file_does_not_stop_the_stream() {
    let (started, row, aborted, entries) = row_changed_during_open("READY", false).await;
    assert!(matches!(started, Ok(ProgressiveStart::Streaming { .. })));
    assert_eq!(row, "PROCESSING");
    assert!(!aborted, "the only playable copy was stopped");
    assert_eq!(entries, 1);
}

#[tokio::test]
async fn a_row_taken_by_another_ingestion_during_a_slow_open_is_refused() {
    let (started, row, aborted, entries) = row_changed_during_open("PROCESSING", true).await;
    assert!(started.is_err());
    assert_eq!(row, "PROCESSING");
    assert!(aborted, "the duplicate stream kept running");
    assert_eq!(entries, 0);
}

/// B7 : au premier `start`, les spools `progressive-*` d'un processus précédent
/// sont supprimés ; les autres fichiers du dossier restent.
#[tokio::test]
async fn stale_progressive_spools_are_removed_on_the_first_start() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let spool_dir = service
        .config()
        .storage
        .directory
        .join(PROGRESSIVE_SPOOL_DIR);
    tokio::fs::create_dir_all(&spool_dir).await.unwrap();
    let stale = spool_dir.join("progressive-0.mp4");
    let keep = spool_dir.join("keep.txt");
    let directory = spool_dir.join("progressive-directory");
    let work = spool_dir.join("acquire-3-main-work");
    let other_work = spool_dir.join("other-work");
    tokio::fs::create_dir(&other_work).await.unwrap();
    // The pictures of a card a previous process was showing.
    let card = spool_dir.join(format!("{CARD_DIR_PREFIX}a1b2c3"));
    tokio::fs::create_dir(&card).await.unwrap();
    tokio::fs::write(card.join("card.png"), b"png")
        .await
        .unwrap();
    let card_file = spool_dir.join(format!("{CARD_DIR_PREFIX}file.png"));
    tokio::fs::write(&card_file, b"not a card directory")
        .await
        .unwrap();
    tokio::fs::write(&stale, b"residu").await.unwrap();
    tokio::fs::write(&keep, b"garde").await.unwrap();
    tokio::fs::create_dir(&work).await.unwrap();
    tokio::fs::write(work.join("cookies.txt"), b"secret")
        .await
        .unwrap();
    tokio::fs::create_dir(&directory).await.unwrap();

    registry
        .start(
            &service,
            "https://example.test/progressive-cleanup.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("flux ouvert");

    assert!(!stale.exists(), "le spool résiduel doit être supprimé");
    assert!(keep.exists(), "un fichier étranger doit survivre");
    assert!(directory.exists(), "un dossier ne doit pas être touché");
    assert!(!work.exists(), "a yt-dlp directory holds cookies");
    assert!(other_work.exists(), "a foreign directory must stay");
    assert!(!card.exists(), "a card directory is left by a stream");
    assert!(card_file.exists(), "only a card directory is removed");
}

/// B7 bis : les spools du nouveau pipeline (`acquire-*`, `normalized-*`) et le
/// fichier de cookies yt-dlp sont eux aussi des résidus ; un fichier étranger
/// survit.
#[tokio::test]
async fn stale_acquire_and_normalized_spools_are_removed_on_the_first_start() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let spool_dir = service
        .config()
        .storage
        .directory
        .join(PROGRESSIVE_SPOOL_DIR);
    tokio::fs::create_dir_all(&spool_dir).await.unwrap();
    let stale = [
        spool_dir.join("acquire-7-main"),
        spool_dir.join("acquire-7-audio"),
        spool_dir.join("normalized-3.mp4"),
        spool_dir.join("normalized-4.mp3"),
        spool_dir.join("cookies.txt"),
    ];
    let keep = spool_dir.join("keep.txt");
    let lookalike = spool_dir.join("keep-normalized-copy.txt");
    let directory = spool_dir.join("acquire-directory");
    for path in &stale {
        tokio::fs::write(path, b"residu").await.unwrap();
    }
    tokio::fs::write(&keep, b"garde").await.unwrap();
    tokio::fs::write(&lookalike, b"garde aussi").await.unwrap();
    tokio::fs::create_dir(&directory).await.unwrap();

    registry
        .start(
            &service,
            "https://example.test/progressive-cleanup-new-pipeline.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("flux ouvert");

    for path in &stale {
        assert!(
            !path.exists(),
            "le résidu {} doit être supprimé",
            path.display()
        );
    }
    assert!(keep.exists(), "un fichier étranger doit survivre");
    assert!(
        lookalike.exists(),
        "seuls les préfixes de spools doivent être supprimés"
    );
    assert!(directory.exists(), "un dossier ne doit pas être touché");
}

/// Aucun pipeline libre : le second `start` est refusé avant d'appeler
/// l'opener, pour que la route retombe sur l'ingestion complète.
#[tokio::test]
async fn no_free_pipeline_falls_back_to_full_ingestion() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let limits = ProgressiveLimits {
        pipelines: Arc::new(Semaphore::new(1)),
        nvenc: Arc::new(Semaphore::new(3)),
    };
    let (_dir, service, registry) = fixture_with_limits(plan.clone(), limits).await;

    let first = registry
        .start(
            &service,
            "https://example.test/progressive-pipeline-first.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("premier flux");
    let first_asset = match first {
        ProgressiveStart::Streaming { asset, .. } => asset.id,
        _ => panic!("flux attendu"),
    };
    assert_eq!(plan.opens(), 1);

    let error = registry
        .start(
            &service,
            "https://example.test/progressive-pipeline-second.mp4",
            &guild(),
            test_now(),
        )
        .await
        .err()
        .expect("le second flux doit être refusé faute de pipeline");
    assert!(
        matches!(
            error,
            MediaServiceError::Media(ref error) if error.is(MediaErrorCode::UnsupportedSource)
        ),
        "{error:?}"
    );
    assert_eq!(
        plan.opens(),
        1,
        "le refus doit précéder l'ouverture du pipeline"
    );
    assert_eq!(registry.len().await, 1);
    assert_eq!(
        registry.reserved_len().await,
        0,
        "le refus doit rendre la réservation"
    );
    assert!(registry.is_active(&first_asset).await);
}

/// Le permit d'un pipeline revient au registre quand l'entrée est retirée.
#[tokio::test]
async fn permits_return_when_the_entry_retires() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let limits = ProgressiveLimits {
        pipelines: Arc::new(Semaphore::new(1)),
        nvenc: Arc::new(Semaphore::new(3)),
    };
    let (_dir, service, registry) = fixture_with_limits(plan.clone(), limits).await;

    let first = registry
        .start(
            &service,
            "https://example.test/progressive-release-first.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("premier flux");
    let first_asset = match first {
        ProgressiveStart::Streaming { asset, .. } => asset.id,
        _ => panic!("flux attendu"),
    };

    registry.close(&first_asset).await;
    assert_eq!(registry.len().await, 0);

    let second = registry
        .start(
            &service,
            "https://example.test/progressive-release-second.mp4",
            &guild(),
            test_now(),
        )
        .await
        .expect("le permit doit être rendu avec l'entrée");
    assert!(matches!(second, ProgressiveStart::Streaming { .. }));
    assert_eq!(plan.opens(), 2);
}

/// A file being uploaded, as its stream receives it.
fn upload_input(dir: &TempDir, name: &str) -> (GrowingWriter, BorrowedFile) {
    let (writer, file) = growing_file(dir.path().join(name)).unwrap();
    let input = BorrowedFile {
        file,
        owner: Arc::new(()),
    };
    (writer, input)
}

const PENDING_KEY: &str = "upload:pending:0001";
const REAL_KEY: &str = "upload:sha256:cafe";

fn pending_upload() -> MediaSource {
    MediaSource::from_pending_upload("clip.mp4", "0001")
}

fn known_upload() -> MediaSource {
    MediaSource::from_upload("clip.mp4", "cafe")
}

/// The content hash is unknown until the last byte: the stream of an upload
/// lives under a temporary key.
#[tokio::test]
async fn an_upload_streams_under_its_temporary_key() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (dir, service, registry) = fixture(plan.clone()).await;
    let (_writer, input) = upload_input(&dir, "upload.bin");
    let path = input.file.path().to_path_buf();
    let guild = guild();

    let started = registry
        .start_upload(&service, pending_upload(), input, &guild, test_now())
        .await
        .expect("stream");
    let ProgressiveStart::Streaming { asset, head } = started else {
        panic!("a stream was expected");
    };

    assert_eq!(asset.source_hash, PENDING_KEY);
    assert_eq!(asset.source_url, "upload:clip.mp4");
    assert_eq!(asset.duration_cs, Some(4_200));
    assert_eq!(head.duration_cs, Some(4_200));
    assert!(registry.is_active(&asset.id).await);
    assert_eq!(registry.waiters(&asset.id).await, vec![(guild, None)]);
    assert_eq!(*plan.files.lock().unwrap(), vec![path]);
    assert_eq!(registry.reserved_len().await, 0);
}

/// Once its bytes are known, the same file sent again joins the stream.
#[tokio::test]
async fn a_rekeyed_upload_is_joined_by_the_same_file() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (dir, service, registry) = fixture(plan.clone()).await;
    let (_writer, input) = upload_input(&dir, "first.bin");
    let started = registry
        .start_upload(&service, pending_upload(), input, &guild(), test_now())
        .await
        .expect("stream");
    let ProgressiveStart::Streaming { asset, .. } = started else {
        panic!("a stream was expected");
    };

    assert!(registry
        .rekey_upload(&service, asset.id, REAL_KEY, test_now())
        .await
        .expect("rekey"));

    let row = service
        .db()
        .media_assets()
        .get(asset.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.source_hash, REAL_KEY);
    let (_writer, second) = upload_input(&dir, "second.bin");
    let joined = registry
        .start_upload(&service, known_upload(), second, &guild(), test_now())
        .await
        .expect("joined");
    let ProgressiveStart::Joined { asset: shared } = joined else {
        panic!("the second upload should join the first");
    };
    assert_eq!(shared.id, asset.id);
    assert_eq!(plan.opens(), 1, "the same file was opened twice");
}

/// Two media never share a key: the first owner keeps it.
#[tokio::test]
async fn a_taken_key_leaves_the_temporary_one() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (dir, service, registry) = fixture(plan).await;
    let ttl = time::Duration::hours(1);
    let owner = assets::begin_processing(service.db(), &known_upload(), test_now(), ttl)
        .await
        .unwrap();
    let (_writer, input) = upload_input(&dir, "upload.bin");
    let started = registry
        .start_upload(&service, pending_upload(), input, &guild(), test_now())
        .await
        .expect("stream");
    let ProgressiveStart::Streaming { asset, .. } = started else {
        panic!("a stream was expected");
    };

    assert!(!registry
        .rekey_upload(&service, asset.id, REAL_KEY, test_now())
        .await
        .expect("no database error"));

    let rows = service.db().media_assets();
    let streamed = rows.get(asset.id).await.unwrap().unwrap();
    assert_eq!(streamed.source_hash, PENDING_KEY);
    let kept = rows.get_by_source_hash(REAL_KEY).await.unwrap().unwrap();
    assert_eq!(kept.id, owner.id);
    // The registry did not take the key either: nobody joins this stream.
    let (_writer, second) = upload_input(&dir, "second.bin");
    let refused = registry
        .start_upload(&service, known_upload(), second, &guild(), test_now())
        .await;
    assert!(refused.is_err(), "the key belongs to another ingestion");
}

/// A file the server already has needs no stream.
#[tokio::test]
async fn a_known_upload_is_served_from_the_cache() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (dir, service, registry) = fixture(plan.clone()).await;
    let path = dir.path().join("known.png");
    std::fs::write(&path, TINY_PNG).unwrap();
    let known = service
        .ingest_file(&path, "known.png", Some("image/png"), "cafe")
        .await
        .expect("known media");
    let (_writer, input) = upload_input(&dir, "upload.bin");

    let started = registry
        .start_upload(&service, known_upload(), input, &guild(), test_now())
        .await
        .expect("cached");

    let ProgressiveStart::Cached(asset) = started else {
        panic!("the known media was expected");
    };
    assert_eq!(asset.id, known.id);
    assert_eq!(plan.opens(), 0);
}

/// A `READY` video of `source` in the cache, with its file. It already has a
/// cover, so the cover task a cache hit starts finds nothing to do (no
/// network, no ffmpeg).
async fn insert_cached_video(service: &MediaService, source: &MediaSource) -> MediaAsset {
    let root = service.storage().root();
    let video_path = root.join(format!("cached-{}.mp4", MediaAssetId::new_v4()));
    std::fs::write(&video_path, b"video").unwrap();
    let video = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: source.source_hash.clone(),
        source_url: source.canonical_url.clone(),
        source_title: None,
        kind: MediaKind::Video,
        mime: "video/mp4".to_owned(),
        duration_sec: Some(10),
        duration_cs: Some(1_000),
        width: None,
        height: None,
        is_vertical: false,
        crop: None,
        storage_path: video_path.to_string_lossy().into_owned(),
        size_bytes: 5,
        status: MediaStatus::Ready,
        error: None,
        last_accessed_at: test_now(),
        expires_at: test_now() + time::Duration::days(1),
        created_at: test_now(),
    };
    let cover_path = root.join(format!("cover-{}.jpg", video.id));
    std::fs::write(&cover_path, b"jpeg").unwrap();
    let cover = MediaAsset {
        id: MediaAssetId::new_v4(),
        source_hash: format!("{}#cover", source.source_hash),
        kind: MediaKind::Image,
        mime: "image/jpeg".to_owned(),
        duration_sec: None,
        duration_cs: None,
        storage_path: cover_path.to_string_lossy().into_owned(),
        size_bytes: 4,
        ..video.clone()
    };
    let assets = service.db().media_assets();
    assets.insert(&video).await.unwrap();
    assets.insert(&cover).await.unwrap();
    assets.set_cover(video.id, Some(cover.id)).await.unwrap();
    video
}

/// A cached video found by a link asks for its cover, as the full ingestion
/// does: a video cached before covers existed, or whose cover failed, gets one.
#[tokio::test]
async fn a_cached_video_link_asks_for_its_cover() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (_dir, service, registry) = fixture(plan.clone()).await;
    let url = "https://example.test/progressive-cached-cover.mp4";
    let source = MediaSource::from_raw(url).unwrap();
    let cached = insert_cached_video(&service, &source).await;

    let started = registry
        .start(&service, url, &guild(), test_now())
        .await
        .expect("cached");

    let ProgressiveStart::Cached(asset) = started else {
        panic!("the cached video was expected");
    };
    assert_eq!(asset.id, cached.id);
    assert_eq!(plan.opens(), 0);
    assert!(
        super::thumbnails::cover_attempted(&source.source_hash),
        "the cached video never asked for its cover"
    );
}

/// The same for a file the server already has: its cover comes from its frames.
#[tokio::test]
async fn a_cached_video_upload_asks_for_its_cover() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (dir, service, registry) = fixture(plan.clone()).await;
    let source = MediaSource::from_upload("clip.mp4", "c0ffee");
    let cached = insert_cached_video(&service, &source).await;
    let (_writer, input) = upload_input(&dir, "upload.bin");

    let started = registry
        .start_upload(&service, source.clone(), input, &guild(), test_now())
        .await
        .expect("cached");

    let ProgressiveStart::Cached(asset) = started else {
        panic!("the cached video was expected");
    };
    assert_eq!(asset.id, cached.id);
    assert_eq!(plan.opens(), 0);
    assert!(
        super::thumbnails::cover_attempted(&source.source_hash),
        "the cached video never asked for its cover"
    );
}

/// A refused upload keeps its file: it is ingested the ordinary way.
#[tokio::test]
async fn an_upload_without_a_free_pipeline_is_refused() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let limits = ProgressiveLimits {
        pipelines: Arc::new(Semaphore::new(0)),
        nvenc: Arc::new(Semaphore::new(3)),
    };
    let (dir, service, registry) = fixture_with_limits(plan.clone(), limits).await;
    let (_writer, input) = upload_input(&dir, "upload.bin");
    let file = input.file.clone();

    let refused = registry
        .start_upload(&service, pending_upload(), input, &guild(), test_now())
        .await;

    assert!(refused.is_err());
    assert_eq!(plan.opens(), 0);
    assert!(!file.is_finished() && file.path().exists());
    assert!(service
        .db()
        .media_assets()
        .get_by_source_hash(PENDING_KEY)
        .await
        .unwrap()
        .is_none());
}

/// Without an opener that knows files, an upload is never streamed.
#[tokio::test]
async fn an_opener_without_files_refuses_the_uploads() {
    struct LinksOnly;
    #[async_trait]
    impl ProgressiveOpener for LinksOnly {
        async fn open(
            &self,
            _config: &MediaConfig,
            _source: &MediaSource,
            _resolved: Option<&ResolvedMedia>,
            _spool_dir: &Path,
        ) -> MediaResult<Arc<dyn ProgressiveSource>> {
            Err(MediaError::new(MediaErrorCode::DownloadFailed, "link"))
        }
    }
    let dir = TempDir::new().unwrap();
    let (_writer, input) = upload_input(&dir, "upload.bin");
    let config = MediaConfig::default();

    let error = LinksOnly
        .declared_duration(&config, &input.file)
        .await
        .expect_err("no duration");
    assert!(error.is(MediaErrorCode::UnsupportedSource));
    let Err(error) = LinksOnly.open_file(&config, input, dir.path()).await else {
        panic!("no stream was expected");
    };
    assert!(error.is(MediaErrorCode::UnsupportedSource));
}

/// A stream of the same content keeps the key it opened with.
#[tokio::test]
async fn two_streams_never_share_a_key() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG));
    let (dir, service, registry) = fixture(plan).await;
    let mut ids = Vec::new();
    for id in ["0001", "0002"] {
        let (_writer, input) = upload_input(&dir, id);
        let source = MediaSource::from_pending_upload("clip.mp4", id);
        let started = registry
            .start_upload(&service, source, input, &guild(), test_now())
            .await
            .expect("stream");
        let ProgressiveStart::Streaming { asset, .. } = started else {
            panic!("a stream was expected");
        };
        ids.push(asset.id);
    }

    let rekey = |id| registry.rekey_upload(&service, id, REAL_KEY, test_now());
    assert!(rekey(ids[0]).await.expect("first"));
    // Only the registry knows the key: the row was deleted meanwhile.
    sqlx::query("UPDATE media_assets SET source_hash = 'elsewhere' WHERE id = ?")
        .bind(ids[0].to_canonical())
        .execute(service.db().pool())
        .await
        .unwrap();
    assert!(!rekey(ids[1]).await.expect("second"));
    assert!(!rekey(MediaAssetId::new_v4()).await.expect("unknown stream"));
}

/// A stream being opened under a key keeps it.
#[tokio::test]
async fn the_key_of_a_stream_being_opened_is_taken() {
    let plan = Arc::new(OpenerPlan::new(TINY_PNG).with_delay(Duration::from_millis(400)));
    let (dir, service, registry) = fixture(plan).await;
    let registry = Arc::new(registry);
    let (_writer, input) = upload_input(&dir, "first.bin");
    let started = registry
        .start_upload(&service, pending_upload(), input, &guild(), test_now())
        .await
        .expect("stream");
    let ProgressiveStart::Streaming { asset, .. } = started else {
        panic!("a stream was expected");
    };
    let (_writer, second) = upload_input(&dir, "second.bin");
    let opening = tokio::spawn({
        let registry = Arc::clone(&registry);
        let service = Arc::clone(&service);
        async move {
            registry
                .start_upload(&service, known_upload(), second, &guild(), test_now())
                .await
        }
    });
    while registry.reserved_len().await == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert!(!registry
        .rekey_upload(&service, asset.id, REAL_KEY, test_now())
        .await
        .expect("no database error"));
    assert!(opening.await.unwrap().is_ok());
}
