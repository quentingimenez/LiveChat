//! A file that can be read while it is still being written.
//!
//! [`growing_file`] creates the file and hands back a [`GrowingWriter`] (the
//! single producer) and a [`GrowingFile`] (a cheap, cloneable view for any
//! number of readers). The writer flushes every appended chunk to disk
//! *before* publishing the new length, so a reader that sees bytes announced
//! can always open the file and read them. Readers wait for bytes that have
//! not arrived yet, which lets playback start before the download or the
//! transcode is over.
//!
//! The file is only deleted by an explicit [`GrowingFile::abort`]; after a
//! normal end it stays the caller's responsibility.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;

use crate::error::{MediaError, MediaErrorCode, MediaResult};

/// Size of the windows a [`GrowingFile::reader`] requests from the file.
const READER_WINDOW: usize = 64 * 1024;

/// Progress published to the readers.
#[derive(Debug, Clone, Copy)]
struct State {
    received: u64,
    finished: bool,
}

/// Data shared between the writer and every view of the file.
struct Shared {
    path: PathBuf,
    state: watch::Sender<State>,
    completed: AtomicBool,
    aborted: AtomicBool,
    failure: OnceLock<MediaError>,
}

impl Shared {
    fn new(path: PathBuf, received: u64, finished: bool) -> Self {
        let (state, _receiver) = watch::channel(State { received, finished });
        Self {
            path,
            state,
            completed: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            failure: OnceLock::new(),
        }
    }

    fn received(&self) -> u64 {
        self.state.borrow().received
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Outcome of the file once it reached a terminal state.
    fn finish_result(&self, received: u64) -> MediaResult<u64> {
        if let Some(error) = self.failure.get() {
            return Err(error.clone());
        }
        if self.is_aborted() && !self.completed.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        Ok(received)
    }
}

fn interrupted() -> MediaError {
    MediaError::new(MediaErrorCode::DownloadFailed, "flux progressif interrompu")
}

/// Creates a growing file at `path` (truncating any previous content).
///
/// Returns the single writer and a readable view of the file.
pub fn growing_file(path: PathBuf) -> MediaResult<(GrowingWriter, GrowingFile)> {
    let file = std::fs::File::create(&path).map_err(|error| {
        MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "création du fichier spool progressif",
            &error,
        )
    })?;
    Ok(with_sink(path, Box::new(tokio::fs::File::from_std(file))))
}

/// Builds a growing file whose writer appends to `sink` instead of the file.
///
/// The sink is expected to land its bytes in the file at `path` once flushed.
fn with_sink(
    path: PathBuf,
    sink: Box<dyn AsyncWrite + Send + Unpin>,
) -> (GrowingWriter, GrowingFile) {
    let shared = Arc::new(Shared::new(path, 0, false));
    let writer = GrowingWriter {
        shared: Arc::clone(&shared),
        sink,
        received: 0,
        done: false,
    };
    (writer, GrowingFile { shared })
}

/// Single producer of a [`GrowingFile`].
///
/// Dropping it without [`GrowingWriter::complete`] fails the file.
pub struct GrowingWriter {
    shared: Arc<Shared>,
    sink: Box<dyn AsyncWrite + Send + Unpin>,
    received: u64,
    done: bool,
}

impl GrowingWriter {
    /// Bytes appended so far.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Readable view of the file being written.
    pub fn file(&self) -> GrowingFile {
        GrowingFile {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Tells whether a reader aborted the file; appending is then pointless.
    pub fn is_aborted(&self) -> bool {
        self.shared.is_aborted()
    }

    /// Writes `bytes`, flushes them, then publishes the new length.
    ///
    /// A write error fails the file (readers see it past the received bytes)
    /// and is also returned. After an abort nothing is written.
    pub async fn append(&mut self, bytes: &[u8]) -> MediaResult<()> {
        if self.shared.is_aborted() {
            return Err(interrupted());
        }
        // `tokio::fs::File::write_all` returns once the write is handed to a
        // blocking thread, not once the bytes are on disk: the buffer must be
        // flushed before a reader is told it can open the file.
        let written = match self.sink.write_all(bytes).await {
            Ok(()) => self.sink.flush().await,
            Err(error) => Err(error),
        };
        if let Err(error) = written {
            let failure = MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "écriture du fichier spool progressif",
                &error,
            );
            self.finalize(Some(failure.clone()), false);
            return Err(failure);
        }
        if self.shared.is_aborted() {
            return Err(interrupted());
        }
        self.received = self
            .received
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        let received = self.received;
        self.shared.state.send_modify(|state| {
            if !state.finished {
                state.received = received;
            }
        });
        Ok(())
    }

    /// Marks the file as complete: readers reach a clean end of file.
    pub fn complete(mut self) {
        self.finalize(None, true);
    }

    /// Fails the file: readers get `error` for bytes past the received ones.
    pub fn fail(mut self, error: MediaError) {
        self.finalize(Some(error), false);
    }

    fn finalize(&mut self, failure: Option<MediaError>, completed: bool) {
        if self.done {
            return;
        }
        self.done = true;
        if let Some(error) = failure {
            // An abort is a deliberate stop, not a failure to report.
            if !self.shared.is_aborted() {
                tracing::debug!(%error, "fichier en croissance interrompu");
                let _previous = self.shared.failure.set(error);
            }
        }
        if completed {
            self.shared.completed.store(true, Ordering::Release);
        }
        self.shared.state.send_modify(|state| state.finished = true);
    }
}

impl Drop for GrowingWriter {
    fn drop(&mut self) {
        self.finalize(
            Some(MediaError::new(
                MediaErrorCode::DownloadFailed,
                "écriture interrompue avant la fin du fichier",
            )),
            false,
        );
    }
}

/// Readable view of a file that is still being written.
#[derive(Clone)]
pub struct GrowingFile {
    shared: Arc<Shared>,
}

impl GrowingFile {
    /// Path of the file on disk.
    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    /// Bytes published so far.
    pub fn received(&self) -> u64 {
        self.shared.received()
    }

    /// Whether the file reached a terminal state (success, failure or abort).
    pub fn is_finished(&self) -> bool {
        self.shared.state.borrow().finished
    }

    /// Error that ended the file, if the writer failed it.
    pub fn failure(&self) -> Option<MediaError> {
        self.shared.failure.get().cloned()
    }

    /// Reads up to `max` bytes from `offset`, waiting for the data.
    ///
    /// Returns as soon as bytes cover `offset` or the file is finished. An
    /// offset already received yields the available bytes even when the file
    /// failed afterwards; an offset not covered by a failed file yields its
    /// error. At the normal end of the file, an offset at the edge yields an
    /// empty vector, and so does any read once the file was aborted.
    pub async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>> {
        if max == 0 {
            return Ok(Vec::new());
        }
        let mut progress = self.shared.state.subscribe();
        loop {
            let state = *progress.borrow_and_update();
            if self.shared.is_aborted() {
                return Ok(Vec::new());
            }
            if offset < state.received {
                let available = state.received - offset;
                let length = usize::try_from(available).unwrap_or(usize::MAX).min(max);
                return self.read_range(offset, length).await;
            }
            if state.finished {
                if let Some(error) = self.shared.failure.get() {
                    return Err(error.clone());
                }
                return Ok(Vec::new());
            }
            if progress.changed().await.is_err() {
                return match self.shared.failure.get() {
                    Some(error) => Err(error.clone()),
                    None => Ok(Vec::new()),
                };
            }
        }
    }

    /// Waits for the end of the file and returns its length.
    ///
    /// The file is kept; deleting it is up to the caller.
    pub async fn wait_finished(&self) -> MediaResult<u64> {
        let mut progress = self.shared.state.subscribe();
        loop {
            let state = *progress.borrow_and_update();
            if state.finished {
                return self.shared.finish_result(state.received);
            }
            if progress.changed().await.is_err() {
                return self.shared.finish_result(state.received);
            }
        }
    }

    /// Waits until at least `bytes` bytes are published.
    ///
    /// Fails if the file ends (error, abort or normal end) before that.
    pub async fn wait_for(&self, bytes: u64) -> MediaResult<()> {
        let mut progress = self.shared.state.subscribe();
        loop {
            let state = *progress.borrow_and_update();
            if state.received >= bytes {
                return Ok(());
            }
            if state.finished || progress.changed().await.is_err() {
                self.shared.finish_result(state.received)?;
                return Err(MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    format!("le fichier s'est terminé avant {bytes} octets"),
                ));
            }
        }
    }

    /// Stops the file and removes it from disk.
    ///
    /// Idempotent. Waiting readers get an empty read and
    /// [`GrowingFile::wait_finished`] fails, unless the file had already
    /// completed successfully.
    pub fn abort(&self) {
        self.shared.aborted.store(true, Ordering::Release);
        self.shared.state.send_modify(|state| state.finished = true);
        let _removed = std::fs::remove_file(&self.shared.path);
    }

    /// Sequential reader starting at `start`.
    ///
    /// It waits for bytes not yet published and ends at the finished length;
    /// a failure of the file surfaces as an I/O error once the received
    /// bytes are consumed, and so does an abort before the end was reached.
    pub fn reader(&self, start: u64) -> impl AsyncRead + Send + Unpin {
        GrowingReader {
            file: self.clone(),
            offset: start,
            pending: None,
            leftover: Vec::new(),
        }
    }

    /// Reads an already published range from the file.
    async fn read_range(&self, offset: u64, length: usize) -> MediaResult<Vec<u8>> {
        let mut file = match tokio::fs::File::open(&self.shared.path).await {
            Ok(file) => file,
            Err(error) => {
                if self.shared.is_aborted() {
                    return Ok(Vec::new());
                }
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "ouverture du fichier spool progressif",
                    &error,
                ));
            }
        };
        if let Err(error) = file.seek(std::io::SeekFrom::Start(offset)).await {
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "positionnement dans le fichier spool progressif",
                &error,
            ));
        }
        let mut bytes = vec![0u8; length];
        if let Err(error) = file.read_exact(&mut bytes).await {
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "lecture du fichier spool progressif",
                &error,
            ));
        }
        Ok(bytes)
    }
}

/// Boxed window read in flight.
type PendingRead = Pin<Box<dyn Future<Output = MediaResult<Vec<u8>>> + Send>>;

/// Sequential reader over a [`GrowingFile`].
struct GrowingReader {
    file: GrowingFile,
    offset: u64,
    pending: Option<PendingRead>,
    /// Bytes read from the file but not yet handed to the caller.
    leftover: Vec<u8>,
}

impl AsyncRead for GrowingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.leftover.is_empty() {
            let pending = this.pending.get_or_insert_with(|| {
                let file = this.file.clone();
                let offset = this.offset;
                Box::pin(async move { file.read_at(offset, READER_WINDOW).await })
            });
            let window = match pending.as_mut().poll(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => {
                    this.pending = None;
                    result.map_err(|error| std::io::Error::other(error.message().to_owned()))?
                }
            };
            if window.is_empty() {
                // End of the file: nothing is filled. An abort also reads as
                // empty, but it is only a clean end when nothing is missing.
                let end = this.file.shared.finish_result(this.file.received());
                return Poll::Ready(match end {
                    Ok(length) if this.offset >= length => Ok(()),
                    Ok(_) => Err(std::io::Error::other(interrupted().message().to_owned())),
                    Err(error) => Err(std::io::Error::other(error.message().to_owned())),
                });
            }
            this.offset = this
                .offset
                .saturating_add(u64::try_from(window.len()).unwrap_or(u64::MAX));
            this.leftover = window;
        }
        let take = this.leftover.len().min(buf.remaining());
        buf.put_slice(&this.leftover[..take]);
        this.leftover.drain(..take);
        Poll::Ready(Ok(()))
    }
}

/// Writers shared by the tests of this crate.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Growing file whose writer appends to `sink`, for tests.
    pub(crate) fn growing_file_with_sink(
        path: PathBuf,
        sink: impl AsyncWrite + Send + Unpin + 'static,
    ) -> (GrowingWriter, GrowingFile) {
        with_sink(path, Box::new(sink))
    }

    /// Sink that defers bytes in memory until `flush`.
    ///
    /// It models the real `tokio::fs::File`: `poll_write` hands the write to
    /// a blocking thread and returns before it reaches the disk; only
    /// `poll_flush` writes the buffer into the real file.
    pub(crate) struct DeferredSpoolWriter {
        path: PathBuf,
        pending: Vec<u8>,
        yielded: bool,
    }

    impl DeferredSpoolWriter {
        pub(crate) fn new(path: PathBuf) -> Self {
            Self {
                path,
                pending: Vec::new(),
                yielded: false,
            }
        }

        fn flush_to_disk(&mut self) -> std::io::Result<()> {
            if self.pending.is_empty() {
                return Ok(());
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            std::io::Write::write_all(&mut file, &self.pending)?;
            std::io::Write::flush(&mut file)?;
            self.pending.clear();
            Ok(())
        }
    }

    impl AsyncWrite for DeferredSpoolWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.pending.extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            // Yield once before touching the disk, like a real blocking-thread
            // hop: a reader woken too early gets to run in this window.
            if !self.yielded {
                self.yielded = true;
                context.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.yielded = false;
            Poll::Ready(self.flush_to_disk())
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(self.flush_to_disk())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::sync::oneshot;

    use super::testing::{growing_file_with_sink, DeferredSpoolWriter};
    use super::*;

    fn new_file(dir: &TempDir) -> (GrowingWriter, GrowingFile) {
        growing_file(dir.path().join("growing.bin")).expect("growing file")
    }

    #[tokio::test]
    async fn read_at_waits_for_appended_bytes() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        let (sender, mut receiver) = oneshot::channel();
        let reader = {
            let file = file.clone();
            tokio::spawn(async move {
                let _sent = sender.send(file.read_at(0, 4).await);
            })
        };

        let pending = tokio::time::timeout(Duration::from_millis(30), &mut receiver).await;
        assert!(pending.is_err(), "read_at must wait for the bytes");

        writer.append(b"abcd").await.expect("append");
        let bytes = tokio::time::timeout(Duration::from_secs(5), receiver)
            .await
            .expect("reader woke up")
            .expect("result channel")
            .expect("read");
        assert_eq!(bytes, b"abcd");
        assert_eq!(file.received(), 4);
        reader.await.expect("reader task");
        writer.complete();
    }

    /// The removal of a file that was whole does not change how it ended.
    #[tokio::test]
    async fn a_file_is_finished_once_and_stays_whole() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        assert!(!file.is_finished());
        writer.append(b"abc").await.expect("append");
        assert!(!file.is_finished());
        writer.complete();
        file.abort();
        assert!(file.is_finished());
        assert_eq!(file.wait_finished().await.expect("whole"), 3);
    }

    #[tokio::test]
    async fn read_at_after_complete_returns_empty_at_end() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        writer.append(b"abc").await.expect("append");
        writer.complete();

        assert!(file.is_finished());
        assert_eq!(file.wait_finished().await.expect("finished"), 3);
        assert_eq!(file.read_at(1, 8).await.expect("covered"), b"bc");
        assert!(file.read_at(3, 2).await.expect("at end").is_empty());
        assert!(file.read_at(9, 2).await.expect("past end").is_empty());
    }

    #[tokio::test]
    async fn failed_file_returns_its_error_past_received_bytes() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        writer.append(b"abcde").await.expect("append");
        writer.fail(MediaError::new(
            MediaErrorCode::DownloadFailed,
            "network cut",
        ));

        assert_eq!(file.read_at(0, 3).await.expect("covered"), b"abc");
        let error = file.read_at(5, 3).await.expect_err("past received");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert!(error.message().contains("network cut"));
        let error = file.wait_finished().await.expect_err("failed");
        assert!(error.message().contains("network cut"));
    }

    #[tokio::test]
    async fn dropped_writer_fails_the_file() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        writer.append(b"ab").await.expect("append");
        drop(writer);

        assert!(file.is_finished());
        let error = file.wait_finished().await.expect_err("failed");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        let error = file.read_at(2, 1).await.expect_err("past received");
        assert!(error.is(MediaErrorCode::DownloadFailed));
        assert_eq!(file.read_at(0, 8).await.expect("covered"), b"ab");
    }

    #[tokio::test]
    async fn abort_wakes_readers_with_empty_and_removes_the_file() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        writer.append(b"abcd").await.expect("append");
        let reader = {
            let file = file.clone();
            tokio::spawn(async move { file.read_at(8, 2).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;

        file.abort();
        file.abort();

        let bytes = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("reader woke up")
            .expect("reader task")
            .expect("read after abort");
        assert!(bytes.is_empty());
        assert!(!file.path().exists());
        assert!(file.read_at(0, 4).await.expect("read").is_empty());
        let error = file.wait_finished().await.expect_err("aborted");
        assert!(error.message().contains("interrompu"));
        assert!(writer.is_aborted());
        assert!(writer.append(b"x").await.is_err());
        assert_eq!(file.failure(), None);
    }

    #[tokio::test]
    async fn reader_streams_every_byte_then_ends() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        let mut reader = file.reader(0);
        let collector = tokio::spawn(async move {
            let mut collected = Vec::new();
            reader
                .read_to_end(&mut collected)
                .await
                .expect("read to end");
            collected
        });

        writer.append(&[1, 2, 3]).await.expect("append");
        writer.append(&[4]).await.expect("append");
        writer.complete();

        let collected = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("reader finished")
            .expect("collector task");
        assert_eq!(collected, [1, 2, 3, 4]);

        let mut tail = Vec::new();
        file.reader(2)
            .read_to_end(&mut tail)
            .await
            .expect("tail read");
        assert_eq!(tail, [3, 4]);
    }

    #[tokio::test]
    async fn a_reader_of_an_aborted_complete_file_fails_before_its_end() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        writer.append(b"abcd").await.expect("append");
        writer.complete();
        let mut reader = file.reader(2);

        file.abort();

        let mut collected = Vec::new();
        let error = reader
            .read_to_end(&mut collected)
            .await
            .expect_err("a truncated read is not a clean end");
        assert!(error.to_string().contains("interrompu"), "{error}");
        // Everything was already read: the end is clean.
        let mut tail = Vec::new();
        file.reader(4)
            .read_to_end(&mut tail)
            .await
            .expect("nothing is missing");
        assert!(tail.is_empty());
    }

    #[tokio::test]
    async fn a_reader_of_an_aborted_unfinished_file_fails() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        writer.append(b"abcd").await.expect("append");
        file.abort();

        let mut collected = Vec::new();
        assert!(file.reader(4).read_to_end(&mut collected).await.is_err());
    }

    #[tokio::test]
    async fn wait_for_resolves_on_bytes_and_fails_at_the_end() {
        let dir = TempDir::new().expect("temp dir");
        let (mut writer, file) = new_file(&dir);
        let waiter = {
            let file = file.clone();
            tokio::spawn(async move { file.wait_for(3).await })
        };
        writer.append(b"ab").await.expect("append");
        assert!(!waiter.is_finished());
        writer.append(b"c").await.expect("append");
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("woke up")
            .expect("waiter task")
            .expect("enough bytes");

        writer.complete();
        file.wait_for(3).await.expect("already there");
        let error = file.wait_for(4).await.expect_err("ended early");
        assert!(error.is(MediaErrorCode::DownloadFailed));
    }

    #[tokio::test]
    async fn append_flushes_before_publishing() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("growing.bin");
        let (mut writer, file) =
            growing_file_with_sink(path.clone(), DeferredSpoolWriter::new(path));
        let reader = {
            let file = file.clone();
            tokio::spawn(async move {
                let expected: [&[u8]; 3] = [b"abcd", b"efgh", b"ijkl"];
                let mut offset = 0usize;
                for chunk in expected {
                    let bytes = file
                        .read_at(u64::try_from(offset).expect("offset"), chunk.len())
                        .await
                        .expect("read a published chunk");
                    assert_eq!(bytes, chunk, "bytes of the chunk at offset {offset}");
                    offset = offset.saturating_add(chunk.len());
                }
            })
        };

        for chunk in [b"abcd", b"efgh", b"ijkl"] {
            writer.append(chunk).await.expect("append");
            tokio::task::yield_now().await;
        }
        writer.complete();
        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("reader finished")
            .expect("reader task");
        assert_eq!(file.wait_finished().await.expect("finished"), 12);
    }
}
