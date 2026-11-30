//! Ce que protègent ces tests : le registre des flux progressifs rend la
//! source au serveur pendant la lecture (route média, trigger ws), sa durée
//! lue dans l'en-tête, et la retire exactement une fois. Sans ce contrat, un
//! asset resterait `PROCESSING` sans flux, ou deux lecteurs se partageraient un
//! spool déjà fermé.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use lc_domain::{GuildId, MediaAssetId};
use lc_media::stream::ProgressiveHead;

use super::progressive::{ProgressiveRegistry, ProgressiveSource};

/// Source en mémoire : sert `bytes` comme le ferait le spool, sans réseau.
struct FakeSource {
    head: ProgressiveHead,
    spool: PathBuf,
    bytes: Vec<u8>,
    aborted: AtomicBool,
}

impl FakeSource {
    fn new() -> Self {
        Self {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: Some(6),
                duration_cs: Some(4_200),
                width: Some(1_280),
                height: Some(720),
            },
            spool: PathBuf::from("progressive-test.mp4"),
            bytes: b"abcdef".to_vec(),
            aborted: AtomicBool::new(false),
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

    async fn read_at(&self, offset: u64, max: usize) -> lc_media::MediaResult<Vec<u8>> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.bytes.len());
        let end = start.saturating_add(max).min(self.bytes.len());
        Ok(self.bytes[start..end].to_vec())
    }

    async fn finish(&self) -> lc_media::MediaResult<u64> {
        Ok(self.bytes.len() as u64)
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }
}

fn guild() -> GuildId {
    GuildId::generate()
}

#[tokio::test]
async fn registry_exposes_stream_duration_and_source() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    registry
        .insert_for_test(asset, guild(), Arc::new(FakeSource::new()), Some(4_200))
        .await;

    assert_eq!(registry.len().await, 1);
    assert!(registry.is_active(&asset).await);
    assert_eq!(registry.duration_cs(&asset).await, Some(4_200));
    assert_eq!(
        registry.read_at(&asset, 1, 2).await.expect("flux présent"),
        Ok(b"bc".to_vec())
    );
}

#[tokio::test]
async fn take_removes_the_stream_exactly_once() {
    let registry = ProgressiveRegistry::new();
    let asset = MediaAssetId::new_v4();
    let guild = guild();
    registry
        .insert_for_test(asset, guild.clone(), Arc::new(FakeSource::new()), None)
        .await;

    let taken = registry.take(&asset).await.expect("flux présent");
    assert_eq!(taken.guild_id, guild);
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
    let source = Arc::new(FakeSource::new());
    registry
        .insert_for_test(asset, guild(), source.clone(), None)
        .await;

    registry.close(&asset).await;

    assert!(source.aborted.load(Ordering::SeqCst));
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
