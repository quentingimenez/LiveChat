//! A progressive stream without network or ffmpeg, for the tests of the routes
//! that open one (overlay board, `/ingest`, Discord).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::progressive_head::ProgressiveHead;
use lc_media::resolve::ResolvedMedia;
use lc_media::source::MediaSource;
use tokio::sync::Semaphore;

use crate::media::progressive::{ProgressiveOpener, ProgressiveSource};

/// Valid 1×1 PNG (68 bytes): the normalization copies it without ffmpeg, so a
/// stream can really finish in these tests.
pub(crate) const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5, 0x1C, 0x0C,
    0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

/// What the fake stream opener must do, and how many times it was called.
pub(crate) struct ProgressivePlan {
    opens: AtomicUsize,
    finish_error: Option<String>,
    fail_open: bool,
    /// Title of the link, found once the gate is open.
    title: Option<(String, Arc<Semaphore>)>,
    /// Porte tenue par `finish()` : permet au test d'ordonner la fin du flux.
    finish_gate: Option<Arc<Semaphore>>,
    /// Vrai dès que la tâche de fin a appelé `finish()`.
    finish_started: AtomicBool,
    aborted: Mutex<Vec<Arc<AtomicBool>>>,
}

impl ProgressivePlan {
    pub(crate) fn success() -> Self {
        Self {
            opens: AtomicUsize::new(0),
            finish_error: None,
            fail_open: false,
            title: None,
            finish_gate: None,
            finish_started: AtomicBool::new(false),
            aborted: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing_finish(message: &str) -> Self {
        Self {
            finish_error: Some(message.to_owned()),
            ..Self::success()
        }
    }

    pub(crate) fn failing_open() -> Self {
        Self {
            fail_open: true,
            ..Self::success()
        }
    }

    pub(crate) fn with_finish_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.finish_gate = Some(gate);
        self
    }

    pub(crate) fn with_title(mut self, title: &str, gate: Arc<Semaphore>) -> Self {
        self.title = Some((title.to_owned(), gate));
        self
    }

    pub(crate) fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    pub(crate) fn finish_started(&self) -> bool {
        self.finish_started.load(Ordering::SeqCst)
    }

    pub(crate) fn aborted_flags(&self) -> Vec<Arc<AtomicBool>> {
        self.aborted.lock().unwrap().clone()
    }
}

struct TestProgressiveSource {
    head: ProgressiveHead,
    spool: PathBuf,
    plan: Arc<ProgressivePlan>,
    aborted: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ProgressiveSource for TestProgressiveSource {
    fn head(&self) -> &ProgressiveHead {
        &self.head
    }

    fn spool_path(&self) -> &std::path::Path {
        &self.spool
    }

    fn received_bytes(&self) -> u64 {
        u64::try_from(TINY_PNG.len()).unwrap()
    }

    fn is_finished(&self) -> bool {
        true
    }

    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(TINY_PNG.len());
        let end = start.saturating_add(max).min(TINY_PNG.len());
        Ok(TINY_PNG[start..end].to_vec())
    }

    async fn finish(&self) -> MediaResult<u64> {
        self.plan.finish_started.store(true, Ordering::SeqCst);
        // La porte n'est ouverte que par le test : elle fige la fin du flux
        // jusqu'à ce que l'ordre voulu soit établi.
        let _permit = match &self.plan.finish_gate {
            Some(gate) => Some(gate.acquire().await.map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("porte de fin fermée : {error}"),
                )
            })?),
            None => None,
        };
        match &self.plan.finish_error {
            Some(message) => Err(MediaError::new(
                MediaErrorCode::DownloadFailed,
                message.clone(),
            )),
            None => Ok(u64::try_from(TINY_PNG.len()).unwrap()),
        }
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        let _removed = std::fs::remove_file(&self.spool);
    }
}

pub(crate) struct TestProgressiveOpener {
    pub(crate) plan: Arc<ProgressivePlan>,
}

#[async_trait::async_trait]
impl ProgressiveOpener for TestProgressiveOpener {
    async fn open(
        &self,
        _config: &MediaConfig,
        _source: &MediaSource,
        _resolved: Option<&ResolvedMedia>,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let index = self.plan.opens.fetch_add(1, Ordering::SeqCst);
        if self.plan.fail_open {
            return Err(MediaError::new(
                MediaErrorCode::UnsupportedSource,
                "flux progressif refusé (test)",
            ));
        }
        tokio::fs::create_dir_all(spool_dir)
            .await
            .map_err(|error| {
                MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("dossier spool : {error}"),
                )
            })?;
        let spool = spool_dir.join(format!("progressive-ingestion-{index}.mp4"));
        tokio::fs::write(&spool, TINY_PNG).await.map_err(|error| {
            MediaError::new(
                MediaErrorCode::DownloadFailed,
                format!("écriture spool : {error}"),
            )
        })?;
        let aborted = Arc::new(AtomicBool::new(false));
        self.plan.aborted.lock().unwrap().push(Arc::clone(&aborted));
        Ok(Arc::new(TestProgressiveSource {
            head: ProgressiveHead {
                content_type: "video/mp4".to_owned(),
                total_bytes: Some(u64::try_from(TINY_PNG.len()).unwrap()),
                duration_cs: Some(4_200),
                width: Some(1_280),
                height: Some(720),
                crop: None,
            },
            spool,
            plan: Arc::clone(&self.plan),
            aborted,
        }))
    }

    async fn title(&self, _config: &MediaConfig, _source: &MediaSource) -> Option<String> {
        let (title, gate) = self.plan.title.as_ref()?;
        let _permit = gate.acquire().await.ok()?;
        Some(title.clone())
    }
}
