use crate::models::{FileEntry, TransferDirection, TransferStatus, TransferTask};
use crate::services::runtime::tokio_runtime;
use crate::storage::StorageBackend;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TRACKED_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const TRACKED_STREAM_MAX_IN_FLIGHT_CHUNKS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedStreamError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for TrackedStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackedStreamError::Cancelled => f.write_str("Transfer cancelled"),
            TrackedStreamError::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TrackedStreamError {}

struct StreamChunk {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

enum StreamItem {
    Chunk(StreamChunk),
    EndOfStream,
    Error(TrackedStreamError),
}

type PermitFuture = Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, ()>> + Send>>;

fn broken_pipe_err(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, msg)
}

struct ChannelAsyncWriter {
    tx: std::sync::mpsc::Sender<StreamItem>,
    permits: Arc<Semaphore>,
    cancel_token: CancellationToken,
    pending_permit: Option<PermitFuture>,
}

impl ChannelAsyncWriter {
    fn poll_acquire_permit(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<OwnedSemaphorePermit, &'static str>> {
        if let Some(fut) = self.pending_permit.as_mut() {
            return match fut.as_mut().poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(res) => {
                    self.pending_permit = None;
                    Poll::Ready(res.map_err(|()| "transfer cancelled or stream closed"))
                }
            };
        }

        match self.permits.clone().try_acquire_owned() {
            Ok(permit) => Poll::Ready(Ok(permit)),
            Err(TryAcquireError::NoPermits) => {
                let permits = self.permits.clone();
                let cancel = self.cancel_token.clone();
                let mut fut: PermitFuture = Box::pin(async move {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(()),
                        res = permits.acquire_owned() => res.map_err(|_| ()),
                    }
                });
                match fut.as_mut().poll(cx) {
                    Poll::Pending => {
                        self.pending_permit = Some(fut);
                        Poll::Pending
                    }
                    Poll::Ready(res) => {
                        Poll::Ready(res.map_err(|()| "transfer cancelled or stream closed"))
                    }
                }
            }
            Err(TryAcquireError::Closed) => Poll::Ready(Err("stream semaphore closed")),
        }
    }
}

impl tokio::io::AsyncWrite for ChannelAsyncWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.cancel_token.is_cancelled() {
            self.pending_permit = None;
            return Poll::Ready(Err(broken_pipe_err("transfer cancelled")));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let permit = match self.poll_acquire_permit(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Ok(permit)) => permit,
            Poll::Ready(Err(msg)) => return Poll::Ready(Err(broken_pipe_err(msg))),
        };

        let n = buf.len().min(TRACKED_STREAM_CHUNK_BYTES);
        let chunk = StreamChunk {
            data: buf[..n].to_vec(),
            _permit: permit,
        };
        if self.tx.send(StreamItem::Chunk(chunk)).is_err() {
            return Poll::Ready(Err(broken_pipe_err("tracked download reader dropped")));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.cancel_token.is_cancelled() {
            self.pending_permit = None;
            return Poll::Ready(Err(broken_pipe_err("transfer cancelled")));
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.pending_permit = None;
        if self.cancel_token.is_cancelled() {
            return Poll::Ready(Err(broken_pipe_err("transfer cancelled")));
        }
        Poll::Ready(Ok(()))
    }
}

pub struct TrackedDownloadReader {
    task_id: Uuid,
    rx: std::sync::mpsc::Receiver<StreamItem>,
    current_chunk: Option<StreamChunk>,
    current_offset: usize,
    bytes_delivered: u64,
    finished: bool,
    cancel_token: CancellationToken,
    inner: Arc<RwLock<Vec<ManagedTransfer>>>,
}

impl TrackedDownloadReader {
    pub fn task_id(&self) -> Uuid {
        self.task_id
    }

    pub fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TrackedStreamError> {
        if self.cancel_token.is_cancelled() {
            self.mark_cancelled();
            return Err(TrackedStreamError::Cancelled);
        }
        if self.finished || buf.is_empty() {
            return Ok(0);
        }

        loop {
            if let Some(chunk) = self.current_chunk.as_ref() {
                let remaining = &chunk.data[self.current_offset..];
                if !remaining.is_empty() {
                    let to_copy = remaining.len().min(buf.len());
                    buf[..to_copy].copy_from_slice(&remaining[..to_copy]);
                    self.current_offset += to_copy;
                    self.bytes_delivered = self.bytes_delivered.saturating_add(to_copy as u64);
                    if self.current_offset >= chunk.data.len() {
                        // Drop consumed chunk immediately so its OwnedSemaphorePermit unblocks the producer.
                        self.current_chunk = None;
                        self.current_offset = 0;
                    }
                    return Ok(to_copy);
                }
                self.current_chunk = None;
                self.current_offset = 0;
            }

            match self.rx.recv() {
                Ok(StreamItem::Chunk(chunk)) => {
                    if self.cancel_token.is_cancelled() {
                        self.mark_cancelled();
                        return Err(TrackedStreamError::Cancelled);
                    }
                    if chunk.data.is_empty() {
                        continue;
                    }
                    self.current_chunk = Some(chunk);
                    self.current_offset = 0;
                }
                Ok(StreamItem::EndOfStream) => {
                    if self.cancel_token.is_cancelled() {
                        self.mark_cancelled();
                        return Err(TrackedStreamError::Cancelled);
                    }
                    self.finished = true;
                    finalize_task_status(
                        &self.inner,
                        self.task_id,
                        &self.cancel_token,
                        Ok(()),
                        Some(self.bytes_delivered),
                    );
                    return Ok(0);
                }
                Ok(StreamItem::Error(err)) => {
                    self.finished = true;
                    self.current_chunk = None;
                    self.current_offset = 0;
                    match &err {
                        TrackedStreamError::Cancelled => self.mark_cancelled(),
                        TrackedStreamError::Failed(msg) => {
                            finalize_task_status(
                                &self.inner,
                                self.task_id,
                                &self.cancel_token,
                                Err(msg.clone()),
                                None,
                            );
                        }
                    }
                    return Err(err);
                }
                Err(_) => {
                    self.finished = true;
                    self.current_chunk = None;
                    self.current_offset = 0;
                    if self.cancel_token.is_cancelled() {
                        self.mark_cancelled();
                        return Err(TrackedStreamError::Cancelled);
                    }
                    let msg = "Download stream terminated unexpectedly".to_string();
                    finalize_task_status(
                        &self.inner,
                        self.task_id,
                        &self.cancel_token,
                        Err(msg.clone()),
                        None,
                    );
                    return Err(TrackedStreamError::Failed(msg));
                }
            }
        }
    }

    fn mark_cancelled(&mut self) {
        self.finished = true;
        self.current_chunk = None;
        self.current_offset = 0;
        self.cancel_token.cancel();
        if let Ok(mut guard) = self.inner.write()
            && let Some(item) = guard.iter_mut().find(|m| m.task.id == self.task_id)
            && !matches!(
                item.task.status,
                TransferStatus::Completed | TransferStatus::Failed(_)
            )
        {
            item.task.status = TransferStatus::Cancelled;
            item.task.speed_bytes_per_sec = 0;
        }
    }
}

impl Drop for TrackedDownloadReader {
    fn drop(&mut self) {
        if !self.finished {
            self.mark_cancelled();
        }
    }
}

struct ManagedTransfer {
    task: TransferTask,
    source_backend: Arc<dyn StorageBackend>,
    dest_backend: Option<Arc<dyn StorageBackend>>,
    cancel_token: CancellationToken,
}

fn make_progress_callback(
    inner: Arc<RwLock<Vec<ManagedTransfer>>>,
    id: Uuid,
) -> Arc<dyn Fn(u64) + Send + Sync> {
    let started = Instant::now();
    Arc::new(move |bytes| {
        let elapsed = started.elapsed().as_secs_f64().max(0.001);
        let speed = (bytes as f64 / elapsed) as u64;
        if let Ok(mut guard) = inner.write()
            && let Some(item) = guard.iter_mut().find(|m| m.task.id == id)
        {
            item.task.transferred_bytes = bytes;
            item.task.speed_bytes_per_sec = speed;
        }
    })
}

fn finalize_task_status(
    inner: &Arc<RwLock<Vec<ManagedTransfer>>>,
    id: Uuid,
    cancel_token: &CancellationToken,
    result: Result<(), String>,
    bytes_fallback: Option<u64>,
) {
    let mut guard = inner.write().expect("transfer lock poisoned");
    if let Some(item) = guard.iter_mut().find(|m| m.task.id == id) {
        if matches!(
            item.task.status,
            TransferStatus::Paused | TransferStatus::Cancelled
        ) {
            item.task.speed_bytes_per_sec = 0;
        } else if cancel_token.is_cancelled() {
            item.task.status = TransferStatus::Cancelled;
            item.task.speed_bytes_per_sec = 0;
        } else {
            match result {
                Ok(()) => {
                    item.task.status = TransferStatus::Completed;
                    item.task.speed_bytes_per_sec = 0;
                    if item.task.total_bytes > 0 {
                        item.task.transferred_bytes = item.task.total_bytes;
                    } else if let Some(delivered) = bytes_fallback {
                        item.task.transferred_bytes = item.task.transferred_bytes.max(delivered);
                    }
                }
                Err(msg) => {
                    item.task.status = TransferStatus::Failed(msg);
                    item.task.speed_bytes_per_sec = 0;
                }
            }
        }
    }
}

/// Removes an active directory-crawl cancellation token when `download_entry_to_local_path` exits.
struct CrawlTokenGuard {
    id: Uuid,
    crawl_tokens: Arc<RwLock<HashMap<Uuid, CancellationToken>>>,
}

impl Drop for CrawlTokenGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.crawl_tokens.write() {
            guard.remove(&self.id);
        }
    }
}

#[derive(Clone)]
pub struct TransferManager {
    inner: Arc<RwLock<Vec<ManagedTransfer>>>,
    semaphore: Arc<Semaphore>,
    crawl_tokens: Arc<RwLock<HashMap<Uuid, CancellationToken>>>,
}

impl TransferManager {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Vec::new())),
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            crawl_tokens: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Registers a per-crawl cancellation token tracked by `shutdown()`.
    fn register_crawl_token(&self) -> (CancellationToken, CrawlTokenGuard) {
        let id = Uuid::new_v4();
        let token = CancellationToken::new();
        if let Ok(mut guard) = self.crawl_tokens.write() {
            guard.insert(id, token.clone());
        }
        (
            token,
            CrawlTokenGuard {
                id,
                crawl_tokens: self.crawl_tokens.clone(),
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_task(
        &self,
        direction: TransferDirection,
        source_backend: Arc<dyn StorageBackend>,
        source_path: String,
        dest_backend: Option<Arc<dyn StorageBackend>>,
        dest_path: String,
        file_name: String,
        total_bytes: u64,
        initial_status: TransferStatus,
        can_pause_resume: bool,
    ) -> (Uuid, CancellationToken) {
        let id = Uuid::new_v4();
        let cancel_token = CancellationToken::new();
        let task = TransferTask {
            id,
            file_name,
            source_path,
            dest_path,
            direction,
            total_bytes,
            transferred_bytes: 0,
            speed_bytes_per_sec: 0,
            status: initial_status,
            can_pause_resume,
        };

        let mut guard = self.inner.write().expect("transfer lock poisoned");
        guard.push(ManagedTransfer {
            task,
            source_backend,
            dest_backend,
            cancel_token: cancel_token.clone(),
        });
        (id, cancel_token)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &self,
        direction: TransferDirection,
        source_backend: Arc<dyn StorageBackend>,
        source_path: String,
        dest_backend: Arc<dyn StorageBackend>,
        dest_path: String,
        file_name: String,
        total_bytes: u64,
    ) -> Uuid {
        let (id, cancel_token) = self.register_task(
            direction,
            source_backend.clone(),
            source_path.clone(),
            Some(dest_backend.clone()),
            dest_path.clone(),
            file_name,
            total_bytes,
            TransferStatus::Queued,
            true,
        );

        self.spawn_worker(
            id,
            direction,
            source_backend,
            source_path,
            dest_backend,
            dest_path,
            total_bytes,
            cancel_token,
        );
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_worker(
        &self,
        id: Uuid,
        direction: TransferDirection,
        source_backend: Arc<dyn StorageBackend>,
        source_path: String,
        dest_backend: Arc<dyn StorageBackend>,
        dest_path: String,
        total_bytes: u64,
        cancel_token: CancellationToken,
    ) {
        let inner = self.inner.clone();
        let sem = self.semaphore.clone();
        let handle = tokio::runtime::Handle::try_current()
            .unwrap_or_else(|_| tokio_runtime().handle().clone());

        handle.spawn(async move {
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            if cancel_token.is_cancelled() {
                return;
            }

            {
                let mut guard = inner.write().expect("transfer lock poisoned");
                if let Some(item) = guard.iter_mut().find(|m| m.task.id == id) {
                    if matches!(
                        item.task.status,
                        TransferStatus::Paused | TransferStatus::Cancelled
                    ) {
                        return;
                    }
                    item.task.status = TransferStatus::InProgress;
                    item.task.transferred_bytes = 0;
                    item.task.speed_bytes_per_sec = 0;
                }
            }

            let progress_cb = make_progress_callback(inner.clone(), id);
            let (mut reader, mut writer) = tokio::io::duplex(64 * 1024);
            let dl_cancel = cancel_token.clone();
            let ul_cancel = cancel_token.clone();
            let noop_progress: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(|_| {});
            let (dl_progress, ul_progress) = match direction {
                TransferDirection::Download => (progress_cb.clone(), noop_progress),
                TransferDirection::Upload => (noop_progress, progress_cb.clone()),
            };

            let src_fut = async {
                let res = source_backend
                    .download_stream(&source_path, &mut writer, dl_progress, dl_cancel)
                    .await;
                drop(writer);
                res
            };

            let dst_fut = dest_backend.upload_stream(
                &mut reader,
                Some(total_bytes),
                &dest_path,
                ul_progress,
                ul_cancel,
            );

            let res = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => Err(anyhow::anyhow!("Transfer cancelled")),
                r = async { tokio::try_join!(src_fut, dst_fut) } => r.map(|_| ()),
            };

            finalize_task_status(
                &inner,
                id,
                &cancel_token,
                res.map_err(|e| e.to_string()),
                None,
            );
        });
    }

    /// Streams a remote file into a bounded-memory blocking reader tracked in the drawer.
    pub fn open_tracked_download_reader(
        &self,
        source_backend: Arc<dyn StorageBackend>,
        source_path: String,
        file_name: String,
        total_bytes: u64,
        dest_display_label: String,
    ) -> TrackedDownloadReader {
        let (id, cancel_token) = self.register_task(
            TransferDirection::Download,
            source_backend.clone(),
            source_path.clone(),
            None,
            dest_display_label,
            file_name,
            total_bytes,
            TransferStatus::InProgress,
            false,
        );

        let (tx, rx) = std::sync::mpsc::channel::<StreamItem>();
        let permits = Arc::new(Semaphore::new(TRACKED_STREAM_MAX_IN_FLIGHT_CHUNKS));

        let inner_task = self.inner.clone();
        let task_cancel = cancel_token.clone();
        // Run producer on the multi-thread background runtime so blocking read_chunk calls
        // inside single-threaded Tokio contexts (e.g. #[tokio::test]) never starve it.
        tokio_runtime().spawn(async move {
            let progress_cb = make_progress_callback(inner_task.clone(), id);
            let mut writer = ChannelAsyncWriter {
                tx: tx.clone(),
                permits,
                cancel_token: task_cancel.clone(),
                pending_permit: None,
            };

            let dl_cancel = task_cancel.clone();
            let res = tokio::select! {
                biased;
                _ = task_cancel.cancelled() => Err(TrackedStreamError::Cancelled),
                r = source_backend.download_stream(&source_path, &mut writer, progress_cb, dl_cancel) => {
                    match r {
                        Ok(()) if task_cancel.is_cancelled() => Err(TrackedStreamError::Cancelled),
                        Ok(()) => Ok(()),
                        Err(_) if task_cancel.is_cancelled() => Err(TrackedStreamError::Cancelled),
                        Err(e) => Err(TrackedStreamError::Failed(e.to_string())),
                    }
                }
            };

            match res {
                Ok(()) => {
                    let _ = tx.send(StreamItem::EndOfStream);
                }
                Err(TrackedStreamError::Cancelled) => {
                    finalize_task_status(
                        &inner_task,
                        id,
                        &task_cancel,
                        Err("Transfer cancelled".to_string()),
                        None,
                    );
                    let _ = tx.send(StreamItem::Error(TrackedStreamError::Cancelled));
                }
                Err(TrackedStreamError::Failed(msg)) => {
                    finalize_task_status(&inner_task, id, &task_cancel, Err(msg.clone()), None);
                    let _ = tx.send(StreamItem::Error(TrackedStreamError::Failed(msg)));
                }
            }
        });

        TrackedDownloadReader {
            task_id: id,
            rx,
            current_chunk: None,
            current_offset: 0,
            bytes_delivered: 0,
            finished: false,
            cancel_token,
            inner: self.inner.clone(),
        }
    }

    /// Downloads a remote file or directory tree to a local promise target path while tracking each file.
    pub async fn download_entry_to_local_path(
        &self,
        source_backend: Arc<dyn StorageBackend>,
        entry: FileEntry,
        target_local_path: &std::path::Path,
        dest_display_label: String,
    ) -> anyhow::Result<()> {
        if !entry.kind.is_dir_like() {
            return self
                .download_single_file_to_local_path(
                    source_backend,
                    &entry,
                    target_local_path,
                    &dest_display_label,
                )
                .await;
        }

        let (crawl_cancel, _crawl_guard) = self.register_crawl_token();
        let mut visited_dirs: HashSet<String> = HashSet::new();
        visited_dirs.insert(crate::models::normalize_remote_path(&entry.path));
        let mut stack = vec![(entry.path, target_local_path.to_path_buf())];
        while let Some((cur_remote_dir, cur_local_dir)) = stack.pop() {
            if crawl_cancel.is_cancelled() {
                return Err(anyhow::anyhow!("Transfer cancelled"));
            }
            tokio::fs::create_dir_all(&cur_local_dir).await?;
            let children = tokio::select! {
                biased;
                _ = crawl_cancel.cancelled() => return Err(anyhow::anyhow!("Transfer cancelled")),
                res = source_backend.list_dir(&cur_remote_dir) => res?,
            };
            for child in children {
                if crawl_cancel.is_cancelled() {
                    return Err(anyhow::anyhow!("Transfer cancelled"));
                }
                let Some(safe_name) =
                    crate::ui::native_file_list::sanitize_external_drag_component(&child.name)
                else {
                    continue;
                };
                let child_local_path = cur_local_dir.join(&safe_name);
                if child.kind.is_dir_like() {
                    if visited_dirs.insert(crate::models::normalize_remote_path(&child.path)) {
                        stack.push((child.path, child_local_path));
                    }
                } else {
                    self.download_single_file_to_local_path(
                        source_backend.clone(),
                        &child,
                        &child_local_path,
                        &dest_display_label,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn download_single_file_to_local_path(
        &self,
        source_backend: Arc<dyn StorageBackend>,
        entry: &FileEntry,
        local_path: &std::path::Path,
        dest_display_label: &str,
    ) -> anyhow::Result<()> {
        if let Some(parent) = local_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }

        let (id, cancel_token) = self.register_task(
            TransferDirection::Download,
            source_backend.clone(),
            entry.path.clone(),
            None,
            dest_display_label.to_string(),
            entry.name.clone(),
            entry.size,
            TransferStatus::InProgress,
            false,
        );

        if cancel_token.is_cancelled() {
            finalize_task_status(
                &self.inner,
                id,
                &cancel_token,
                Err("Transfer cancelled".to_string()),
                None,
            );
            return Err(anyhow::anyhow!("Transfer cancelled"));
        }

        let mut file = match tokio::fs::File::create(local_path).await {
            Ok(f) => f,
            Err(e) => {
                finalize_task_status(&self.inner, id, &cancel_token, Err(e.to_string()), None);
                return Err(e.into());
            }
        };

        let progress_cb = make_progress_callback(self.inner.clone(), id);
        let dl_cancel = cancel_token.clone();
        let res = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => Err(anyhow::anyhow!("Transfer cancelled")),
            r = source_backend.download_stream(&entry.path, &mut file, progress_cb, dl_cancel) => r,
        };

        // Always drain any in-flight tokio::fs::File State::Busy blocking write before
        // dropping the handle so Windows DeleteFileW never races an open background HANDLE.
        let flush_res = file.flush().await;
        drop(file);

        let res = match res {
            Ok(()) if cancel_token.is_cancelled() => Err(anyhow::anyhow!("Transfer cancelled")),
            Ok(()) => flush_res.map_err(anyhow::Error::from),
            Err(e) => Err(e),
        };

        if let Err(err) = res {
            let _ = tokio::fs::remove_file(local_path).await;
            let outcome = if cancel_token.is_cancelled() {
                Err("Transfer cancelled".to_string())
            } else {
                Err(err.to_string())
            };
            finalize_task_status(&self.inner, id, &cancel_token, outcome, None);
            return Err(err);
        }

        finalize_task_status(&self.inner, id, &cancel_token, Ok(()), None);
        Ok(())
    }

    pub fn pause(&self, task_id: Uuid) {
        let mut guard = self.inner.write().expect("transfer lock poisoned");
        if let Some(item) = guard.iter_mut().find(|m| m.task.id == task_id) {
            if !item.task.can_pause_resume {
                return;
            }
            if matches!(
                item.task.status,
                TransferStatus::InProgress | TransferStatus::Queued
            ) {
                item.task.status = TransferStatus::Paused;
                item.task.speed_bytes_per_sec = 0;
                item.cancel_token.cancel();
            }
        }
    }

    pub fn resume(&self, task_id: Uuid) {
        let params = {
            let mut guard = self.inner.write().expect("transfer lock poisoned");
            if let Some(item) = guard.iter_mut().find(|m| m.task.id == task_id) {
                if !item.task.can_pause_resume {
                    return;
                }
                if matches!(
                    item.task.status,
                    TransferStatus::Paused | TransferStatus::Failed(_)
                ) {
                    let Some(dest_backend) = item.dest_backend.clone() else {
                        return;
                    };
                    let new_token = CancellationToken::new();
                    item.cancel_token = new_token.clone();
                    item.task.status = TransferStatus::Queued;
                    item.task.transferred_bytes = 0;
                    Some((
                        item.task.direction,
                        item.source_backend.clone(),
                        item.task.source_path.clone(),
                        dest_backend,
                        item.task.dest_path.clone(),
                        item.task.total_bytes,
                        new_token,
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((dir, src, src_p, dst, dst_p, total, token)) = params {
            self.spawn_worker(task_id, dir, src, src_p, dst, dst_p, total, token);
        }
    }

    pub fn cancel(&self, task_id: Uuid) {
        let mut guard = self.inner.write().expect("transfer lock poisoned");
        if let Some(item) = guard.iter_mut().find(|m| m.task.id == task_id) {
            item.task.status = TransferStatus::Cancelled;
            item.task.speed_bytes_per_sec = 0;
            item.cancel_token.cancel();
        }
    }

    pub fn clear_completed(&self) {
        let mut guard = self.inner.write().expect("transfer lock poisoned");
        guard.retain(|m| {
            !matches!(
                m.task.status,
                TransferStatus::Completed | TransferStatus::Cancelled
            )
        });
    }

    pub fn shutdown(&self) {
        {
            let mut guard = self.inner.write().expect("transfer lock poisoned");
            for item in guard.iter_mut() {
                item.cancel_token.cancel();
            }
            guard.clear();
        }
        if let Ok(mut crawls) = self.crawl_tokens.write() {
            for token in crawls.values() {
                token.cancel();
            }
            crawls.clear();
        }
    }

    pub fn snapshot(&self) -> Vec<TransferTask> {
        let guard = self.inner.read().expect("transfer lock poisoned");
        guard.iter().map(|m| m.task.clone()).collect()
    }

    pub async fn enqueue_directory_recursive(
        &self,
        direction: TransferDirection,
        source_backend: Arc<dyn StorageBackend>,
        source_dir: String,
        source_is_local: bool,
        dest_backend: Arc<dyn StorageBackend>,
        dest_dir: String,
        dest_is_local: bool,
    ) -> anyhow::Result<usize> {
        let mut stack = vec![(source_dir, dest_dir)];
        let mut enqueued_files = 0usize;

        while let Some((cur_src, cur_dst)) = stack.pop() {
            dest_backend.create_dir(&cur_dst).await?;
            let entries = source_backend.list_dir(&cur_src).await?;
            for entry in entries {
                let child_src = entry.path;
                let child_dst = crate::ui::file_pane::join_local_or_remote(
                    &cur_dst,
                    &entry.name,
                    dest_is_local,
                );
                let _ = source_is_local;
                if entry.kind.is_dir_like() {
                    stack.push((child_src, child_dst));
                } else {
                    self.enqueue(
                        direction,
                        source_backend.clone(),
                        child_src,
                        dest_backend.clone(),
                        child_dst,
                        entry.name,
                        entry.size,
                    );
                    enqueued_files += 1;
                }
            }
        }
        Ok(enqueued_files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{TransferDirection, TransferStatus};
    use crate::storage::local::LocalFileSystem;

    #[tokio::test]
    async fn test_transfer_manager_completes_file_copy_and_tracks_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("source.bin");
        let dst_path = dir.path().join("dest.bin");
        let payload = vec![7u8; 256 * 1024];
        std::fs::write(&src_path, &payload).unwrap();

        let fs: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let mgr = TransferManager::new(2);
        let id = mgr.enqueue(
            TransferDirection::Upload,
            fs.clone(),
            src_path.to_string_lossy().to_string(),
            fs.clone(),
            dst_path.to_string_lossy().to_string(),
            "source.bin".to_string(),
            payload.len() as u64,
        );

        for _ in 0..50 {
            let tasks = mgr.snapshot();
            if tasks[0].status == TransferStatus::Completed {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let tasks = mgr.snapshot();
        assert_eq!(tasks[0].id, id);
        assert_eq!(tasks[0].status, TransferStatus::Completed);
        assert_eq!(tasks[0].transferred_bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&dst_path).unwrap(), payload);
    }

    #[tokio::test]
    async fn test_transfer_manager_pause_and_resume_completes() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("resume_src.bin");
        let dst_path = dir.path().join("resume_dst.bin");
        let payload = vec![9u8; 64 * 1024];
        std::fs::write(&src_path, &payload).unwrap();

        let fs: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let mgr = TransferManager::new(1);
        let id = mgr.enqueue(
            TransferDirection::Download,
            fs.clone(),
            src_path.to_string_lossy().to_string(),
            fs.clone(),
            dst_path.to_string_lossy().to_string(),
            "resume_src.bin".to_string(),
            payload.len() as u64,
        );

        mgr.pause(id);
        assert_eq!(mgr.snapshot()[0].status, TransferStatus::Paused);

        mgr.resume(id);
        for _ in 0..50 {
            if mgr.snapshot()[0].status == TransferStatus::Completed {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(mgr.snapshot()[0].status, TransferStatus::Completed);
    }

    struct SlowCompleteBackend;

    #[async_trait::async_trait]
    impl StorageBackend for SlowCompleteBackend {
        fn protocol_name(&self) -> &'static str {
            "SlowMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            Ok(vec![])
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            _remote_path: &str,
            writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use tokio::io::AsyncWriteExt;
            writer.write_all(&vec![1u8; 1024]).await?;
            writer.flush().await?;
            Ok(())
        }
        async fn upload_stream(
            &self,
            reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 2048];
            let n = reader.read(&mut buf).await?;
            progress(n as u64);
            // Simulate an in-flight network flush where pause/cancel arrives before completion
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_transfer_manager_in_flight_pause_and_cancel_never_complete() {
        let mock: Arc<dyn StorageBackend> = Arc::new(SlowCompleteBackend);
        let mgr = TransferManager::new(2);

        let pause_id = mgr.enqueue(
            TransferDirection::Upload,
            mock.clone(),
            "/src_a".to_string(),
            mock.clone(),
            "/dst_a".to_string(),
            "a.bin".to_string(),
            1024,
        );
        let cancel_id = mgr.enqueue(
            TransferDirection::Upload,
            mock.clone(),
            "/src_b".to_string(),
            mock.clone(),
            "/dst_b".to_string(),
            "b.bin".to_string(),
            1024,
        );

        // Wait until both enter InProgress and report upload progress
        for _ in 0..30 {
            let snap = mgr.snapshot();
            if snap
                .iter()
                .all(|t| t.status == TransferStatus::InProgress && t.transferred_bytes == 1024)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mid_snap = mgr.snapshot();
        assert_eq!(mid_snap[0].transferred_bytes, 1024);

        mgr.pause(pause_id);
        mgr.cancel(cancel_id);

        // Wait past the 120ms mock completion window
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;

        let final_snap = mgr.snapshot();
        let paused_task = final_snap.iter().find(|t| t.id == pause_id).unwrap();
        let cancelled_task = final_snap.iter().find(|t| t.id == cancel_id).unwrap();
        assert_eq!(paused_task.status, TransferStatus::Paused);
        assert_eq!(cancelled_task.status, TransferStatus::Cancelled);
    }

    #[tokio::test]
    async fn test_transfer_manager_recursive_directory_transfer() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        let nested_src = src_dir.path().join("project").join("sub");
        std::fs::create_dir_all(&nested_src).unwrap();
        std::fs::write(src_dir.path().join("project").join("readme.txt"), b"hello").unwrap();
        std::fs::write(nested_src.join("deep.bin"), b"world123").unwrap();

        let fs: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let mgr = TransferManager::new(2);

        let src_root = src_dir.path().join("project").to_string_lossy().to_string();
        let dst_root = dst_dir.path().join("project").to_string_lossy().to_string();

        let count = mgr
            .enqueue_directory_recursive(
                TransferDirection::Upload,
                fs.clone(),
                src_root,
                true,
                fs.clone(),
                dst_root.clone(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(count, 2);

        for _ in 0..50 {
            let snap = mgr.snapshot();
            if snap.len() == 2 && snap.iter().all(|t| t.status == TransferStatus::Completed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert_eq!(
            std::fs::read(dst_dir.path().join("project").join("readme.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(
            std::fs::read(dst_dir.path().join("project").join("sub").join("deep.bin")).unwrap(),
            b"world123"
        );
    }

    #[tokio::test]
    async fn test_transfer_manager_shutdown_cancels_active_and_releases_backends() {
        let mock: Arc<dyn StorageBackend> = Arc::new(SlowCompleteBackend);
        let mgr = TransferManager::new(2);

        mgr.enqueue(
            TransferDirection::Upload,
            mock.clone(),
            "/src_shutdown".to_string(),
            mock.clone(),
            "/dst_shutdown".to_string(),
            "shutdown.bin".to_string(),
            1024,
        );

        for _ in 0..30 {
            let snap = mgr.snapshot();
            if snap.iter().any(|t| t.status == TransferStatus::InProgress) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(Arc::strong_count(&mock) > 1);

        mgr.shutdown();
        assert!(mgr.snapshot().is_empty());

        for _ in 0..30 {
            if Arc::strong_count(&mock) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            Arc::strong_count(&mock),
            1,
            "shutdown must cancel worker tasks and release all StorageBackend Arcs"
        );
    }

    struct SlowStreamingBackend;

    #[async_trait::async_trait]
    impl StorageBackend for SlowStreamingBackend {
        fn protocol_name(&self) -> &'static str {
            "SlowStreamMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            Ok(vec![])
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            _remote_path: &str,
            writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            progress: crate::storage::ProgressCallback,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use tokio::io::AsyncWriteExt;
            writer.write_all(&vec![0xABu8; 1024]).await?;
            writer.flush().await?;
            progress(1024);
            tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("cancelled")),
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => Ok(()),
            }
        }
        async fn upload_stream(
            &self,
            _reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct FailingStreamingBackend;

    #[async_trait::async_trait]
    impl StorageBackend for FailingStreamingBackend {
        fn protocol_name(&self) -> &'static str {
            "FailingStreamMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            Ok(vec![])
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            _remote_path: &str,
            writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use tokio::io::AsyncWriteExt;
            writer.write_all(&vec![0xCDu8; 512]).await?;
            writer.flush().await?;
            progress(512);
            Err(anyhow::anyhow!("socket reset"))
        }
        async fn upload_stream(
            &self,
            _reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_tracked_download_reader_streams_chunks_and_disables_pause_resume() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("video.mp4");
        let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src_path, &payload).unwrap();

        let fs: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let mgr = TransferManager::new(2);
        let mut reader = mgr.open_tracked_download_reader(
            fs,
            src_path.to_string_lossy().to_string(),
            "video.mp4".into(),
            payload.len() as u64,
            "Windows Explorer".into(),
        );

        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].id, reader.task_id());
        assert!(!snap[0].can_pause_resume);
        assert_eq!(snap[0].dest_path, "Windows Explorer");

        mgr.pause(reader.task_id());
        assert_ne!(mgr.snapshot()[0].status, TransferStatus::Paused);

        let task_id = reader.task_id();
        let received = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let mut buf = vec![0u8; 7_000];
            loop {
                let n = reader.read_chunk(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        })
        .await
        .unwrap();

        assert_eq!(received, payload);
        let final_snap = mgr.snapshot();
        assert_eq!(final_snap[0].id, task_id);
        assert_eq!(final_snap[0].status, TransferStatus::Completed);
        assert_eq!(final_snap[0].transferred_bytes, payload.len() as u64);
    }

    #[tokio::test]
    async fn test_tracked_download_reader_early_drop_cancels_task_and_drawer_cancel_propagates() {
        let mock: Arc<dyn StorageBackend> = Arc::new(SlowStreamingBackend);
        let mgr = TransferManager::new(2);

        let mut reader1 = mgr.open_tracked_download_reader(
            mock.clone(),
            "/slow1".into(),
            "slow1.bin".into(),
            4096,
            "Windows Explorer".into(),
        );
        let task1_id = reader1.task_id();
        let reader1 = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; 2048];
            let n = reader1.read_chunk(&mut buf).unwrap();
            assert_eq!(n, 1024);
            reader1
        })
        .await
        .unwrap();
        drop(reader1);

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let snap1 = mgr.snapshot();
        let task1 = snap1.iter().find(|t| t.id == task1_id).unwrap();
        assert_eq!(task1.status, TransferStatus::Cancelled);

        let mut reader2 = mgr.open_tracked_download_reader(
            mock.clone(),
            "/slow2".into(),
            "slow2.bin".into(),
            4096,
            "Windows Explorer".into(),
        );
        let task2_id = reader2.task_id();
        let mut reader2 = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; 2048];
            let n = reader2.read_chunk(&mut buf).unwrap();
            assert_eq!(n, 1024);
            reader2
        })
        .await
        .unwrap();

        let read_handle = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; 2048];
            reader2.read_chunk(&mut buf)
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        mgr.cancel(task2_id);

        let read_res = read_handle.await.unwrap();
        assert_eq!(read_res, Err(TrackedStreamError::Cancelled));

        let snap2 = mgr.snapshot();
        let task2 = snap2.iter().find(|t| t.id == task2_id).unwrap();
        assert_eq!(task2.status, TransferStatus::Cancelled);
    }

    #[tokio::test]
    async fn test_tracked_download_reader_propagates_backend_error_instead_of_false_eof() {
        let mock: Arc<dyn StorageBackend> = Arc::new(FailingStreamingBackend);
        let mgr = TransferManager::new(2);
        let mut reader = mgr.open_tracked_download_reader(
            mock,
            "/broken".into(),
            "broken.bin".into(),
            4096,
            "Windows Explorer".into(),
        );

        let (received, terminal_res) = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let mut buf = vec![0u8; 2048];
            loop {
                match reader.read_chunk(&mut buf) {
                    Ok(0) => return (out, Ok(0)),
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) => return (out, Err(e)),
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(received, vec![0xCDu8; 512]);
        match terminal_res {
            Err(TrackedStreamError::Failed(msg)) => {
                assert!(msg.contains("socket reset"), "unexpected error: {msg}");
            }
            other => panic!("expected Failed(\"socket reset\"), got {other:?}"),
        }

        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 1);
        match &snap[0].status {
            TransferStatus::Failed(msg) => {
                assert!(msg.contains("socket reset"), "unexpected status: {msg}");
            }
            other => panic!("expected TransferStatus::Failed, got {other:?}"),
        }

        mgr.resume(snap[0].id);
        assert!(matches!(
            mgr.snapshot()[0].status,
            TransferStatus::Failed(_)
        ));
    }

    #[tokio::test]
    async fn test_tracked_download_reader_enforces_backpressure_across_many_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("large.bin");
        // > 16 * 64 KiB = 1 MiB to exercise Semaphore backpressure and PermitFuture wakeups.
        let payload: Vec<u8> = (0..(1_500 * 1024)).map(|i| (i % 253) as u8).collect();
        std::fs::write(&src_path, &payload).unwrap();

        let fs: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let mgr = TransferManager::new(1);
        let mut reader = mgr.open_tracked_download_reader(
            fs,
            src_path.to_string_lossy().to_string(),
            "large.bin".into(),
            payload.len() as u64,
            "Windows Explorer".into(),
        );

        let mut received = Vec::with_capacity(payload.len());
        let mut buf = vec![0u8; 13_000];
        loop {
            let n = reader.read_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }

        assert_eq!(received, payload);
        assert_eq!(mgr.snapshot()[0].status, TransferStatus::Completed);
    }

    #[tokio::test]
    async fn test_download_entry_to_local_path_handles_single_file_and_nested_empty_and_nonempty_dirs()
    {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        let single_src = src_dir.path().join("single.txt");
        std::fs::write(&single_src, b"single-payload").unwrap();

        let project_src = src_dir.path().join("project");
        let sub_src = project_src.join("sub");
        let empty_src = project_src.join("empty_dir");
        std::fs::create_dir_all(&sub_src).unwrap();
        std::fs::create_dir_all(&empty_src).unwrap();
        std::fs::write(project_src.join("readme.txt"), b"hello promise").unwrap();
        let binary_payload = vec![0x5Au8; 96 * 1024];
        std::fs::write(sub_src.join("data.bin"), &binary_payload).unwrap();

        let single_entry = crate::models::FileEntry {
            name: "single.txt".into(),
            path: single_src.to_string_lossy().to_string(),
            kind: crate::models::FileKind::File,
            size: 14,
            modified_unix: None,
            permissions: None,
        };
        let dir_entry = crate::models::FileEntry {
            name: "project".into(),
            path: project_src.to_string_lossy().to_string(),
            kind: crate::models::FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        };

        let fs: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let mgr = TransferManager::new(2);

        mgr.download_entry_to_local_path(
            fs.clone(),
            single_entry,
            &dst_dir.path().join("single.txt"),
            "Finder".into(),
        )
        .await
        .unwrap();

        mgr.download_entry_to_local_path(
            fs,
            dir_entry,
            &dst_dir.path().join("project"),
            "Finder".into(),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(dst_dir.path().join("single.txt")).unwrap(),
            b"single-payload"
        );
        assert_eq!(
            std::fs::read(dst_dir.path().join("project").join("readme.txt")).unwrap(),
            b"hello promise"
        );
        assert_eq!(
            std::fs::read(
                dst_dir
                    .path()
                    .join("project")
                    .join("sub")
                    .join("data.bin")
            )
            .unwrap(),
            binary_payload
        );
        assert!(dst_dir.path().join("project").join("empty_dir").is_dir());

        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 3);
        for task in snap {
            assert!(!task.can_pause_resume);
            assert_eq!(task.dest_path, "Finder");
            assert_eq!(task.status, TransferStatus::Completed);
        }
    }

    #[tokio::test]
    async fn test_download_entry_to_local_path_cleans_up_partial_file_on_failure() {
        let dst_dir = tempfile::tempdir().unwrap();
        let target_file = dst_dir.path().join("partial.bin");
        let mock: Arc<dyn StorageBackend> = Arc::new(FailingStreamingBackend);
        let mgr = TransferManager::new(2);

        let entry = crate::models::FileEntry {
            name: "partial.bin".into(),
            path: "/partial.bin".into(),
            kind: crate::models::FileKind::File,
            size: 4096,
            modified_unix: None,
            permissions: None,
        };

        let err = mgr
            .download_entry_to_local_path(mock, entry, &target_file, "Finder".into())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("socket reset"));
        assert!(
            !target_file.exists(),
            "partial output file must be removed on failure"
        );

        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(!snap[0].can_pause_resume);
        assert!(matches!(&snap[0].status, TransferStatus::Failed(msg) if msg.contains("socket reset")));
    }

    struct TraversalMockBackend;

    #[async_trait::async_trait]
    impl StorageBackend for TraversalMockBackend {
        fn protocol_name(&self) -> &'static str {
            "TraversalMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            Ok(vec![
                crate::models::FileEntry {
                    name: "..".into(),
                    path: "/evil_parent".into(),
                    kind: crate::models::FileKind::File,
                    size: 4,
                    modified_unix: None,
                    permissions: None,
                },
                crate::models::FileEntry {
                    name: "../bad:name?.txt".into(),
                    path: "/safe_payload".into(),
                    kind: crate::models::FileKind::File,
                    size: 7,
                    modified_unix: None,
                    permissions: None,
                },
            ])
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            remote_path: &str,
            writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use tokio::io::AsyncWriteExt;
            assert_eq!(remote_path, "/safe_payload");
            writer.write_all(b"scrubed").await?;
            writer.flush().await?;
            progress(7);
            Ok(())
        }
        async fn upload_stream(
            &self,
            _reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_download_entry_to_local_path_sanitizes_child_names_and_handles_cancel() {
        let dst_dir = tempfile::tempdir().unwrap();
        let target_root = dst_dir.path().join("drop_dir");

        let traversal_mock: Arc<dyn StorageBackend> = Arc::new(TraversalMockBackend);
        let mgr = TransferManager::new(2);
        let dir_entry = crate::models::FileEntry {
            name: "drop_dir".into(),
            path: "/remote_dir".into(),
            kind: crate::models::FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        };
        mgr.download_entry_to_local_path(
            traversal_mock,
            dir_entry,
            &target_root,
            "Finder".into(),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(target_root.join(".._bad_name_.txt")).unwrap(),
            b"scrubed"
        );
        assert!(!dst_dir.path().join("bad:name?.txt").exists());

        let slow_mock: Arc<dyn StorageBackend> = Arc::new(SlowStreamingBackend);
        let cancel_target = dst_dir.path().join("cancelled.bin");
        let mgr_cancel = mgr.clone();
        let cancel_target_clone = cancel_target.clone();
        let handle = tokio::spawn(async move {
            let entry = crate::models::FileEntry {
                name: "cancelled.bin".into(),
                path: "/slow".into(),
                kind: crate::models::FileKind::File,
                size: 4096,
                modified_unix: None,
                permissions: None,
            };
            mgr_cancel
                .download_entry_to_local_path(
                    slow_mock,
                    entry,
                    &cancel_target_clone,
                    "Finder".into(),
                )
                .await
        });

        let mut cancelled_id = None;
        for _ in 0..50 {
            if let Some(t) = mgr
                .snapshot()
                .into_iter()
                .find(|t| t.file_name == "cancelled.bin" && t.transferred_bytes == 1024)
            {
                cancelled_id = Some(t.id);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let cancelled_id = cancelled_id.expect("cancelled.bin task should stream initial bytes");
        assert!(cancel_target.exists());
        mgr.cancel(cancelled_id);

        assert!(handle.await.unwrap().is_err());
        assert!(!cancel_target.exists());
        let final_task = mgr
            .snapshot()
            .into_iter()
            .find(|t| t.id == cancelled_id)
            .unwrap();
        assert_eq!(final_task.status, TransferStatus::Cancelled);
    }

    struct UnflushedStreamingBackend {
        fail_after_write: bool,
    }

    #[async_trait::async_trait]
    impl StorageBackend for UnflushedStreamingBackend {
        fn protocol_name(&self) -> &'static str {
            "UnflushedMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            Ok(vec![])
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            _remote_path: &str,
            writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            progress: crate::storage::ProgressCallback,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use tokio::io::AsyncWriteExt;
            // Intentionally write a large buffer WITHOUT calling writer.flush() so
            // tokio::fs::File remains in State::Busy across error/cancellation.
            let payload = vec![0xEFu8; 512 * 1024];
            writer.write_all(&payload).await?;
            progress(payload.len() as u64);
            if self.fail_after_write {
                return Err(anyhow::anyhow!("abrupt disconnect before flush"));
            }
            tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("cancelled before flush")),
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => Ok(()),
            }
        }
        async fn upload_stream(
            &self,
            _reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_download_entry_to_local_path_removes_partial_file_without_backend_flush() {
        let dst_dir = tempfile::tempdir().unwrap();
        let mgr = TransferManager::new(2);

        // 1. Failure path without flush across repeated runs to catch State::Busy handle races.
        let fail_backend: Arc<dyn StorageBackend> = Arc::new(UnflushedStreamingBackend {
            fail_after_write: true,
        });
        for i in 0..10 {
            let target_file = dst_dir.path().join(format!("unflushed_fail_{i}.bin"));
            let entry = crate::models::FileEntry {
                name: format!("unflushed_fail_{i}.bin"),
                path: "/unflushed_fail".into(),
                kind: crate::models::FileKind::File,
                size: 512 * 1024,
                modified_unix: None,
                permissions: None,
            };
            let err = mgr
                .download_entry_to_local_path(
                    fail_backend.clone(),
                    entry,
                    &target_file,
                    "Finder".into(),
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("abrupt disconnect before flush"));
            assert!(
                !target_file.exists(),
                "partial file {target_file:?} must not remain on disk after unflushed failure"
            );
            // Verify no Windows delete-pending HANDLE remains open by recreating & removing immediately.
            std::fs::File::create(&target_file)
                .expect("target path must be immediately reusable after failure cleanup");
            std::fs::remove_file(&target_file).unwrap();
        }

        // 2. Cancellation path without flush.
        let cancel_backend: Arc<dyn StorageBackend> = Arc::new(UnflushedStreamingBackend {
            fail_after_write: false,
        });
        for i in 0..5 {
            let file_name = format!("unflushed_cancel_{i}.bin");
            let target_file = dst_dir.path().join(&file_name);
            let mgr_cancel = mgr.clone();
            let cancel_backend_clone = cancel_backend.clone();
            let target_clone = target_file.clone();
            let file_name_clone = file_name.clone();
            let handle = tokio::spawn(async move {
                let entry = crate::models::FileEntry {
                    name: file_name_clone,
                    path: "/unflushed_cancel".into(),
                    kind: crate::models::FileKind::File,
                    size: 512 * 1024,
                    modified_unix: None,
                    permissions: None,
                };
                mgr_cancel
                    .download_entry_to_local_path(
                        cancel_backend_clone,
                        entry,
                        &target_clone,
                        "Finder".into(),
                    )
                    .await
            });

            let mut task_id = None;
            for _ in 0..50 {
                if let Some(t) = mgr
                    .snapshot()
                    .into_iter()
                    .find(|t| t.file_name == file_name && t.transferred_bytes == 512 * 1024)
                {
                    task_id = Some(t.id);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let task_id = task_id.expect("unflushed cancel task should report written bytes");
            mgr.cancel(task_id);
            assert!(handle.await.unwrap().is_err());
            assert!(
                !target_file.exists(),
                "partial file {target_file:?} must not remain on disk after unflushed cancel"
            );
            std::fs::File::create(&target_file)
                .expect("target path must be immediately reusable after cancel cleanup");
            std::fs::remove_file(&target_file).unwrap();
        }
    }

    struct CyclicDirBackend {
        list_a_calls: std::sync::atomic::AtomicUsize,
        list_b_calls: std::sync::atomic::AtomicUsize,
        dl_a_calls: std::sync::atomic::AtomicUsize,
        dl_b_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl StorageBackend for CyclicDirBackend {
        fn protocol_name(&self) -> &'static str {
            "CyclicMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            use std::sync::atomic::Ordering;
            match crate::models::normalize_remote_path(path).as_str() {
                "/dir_a" => {
                    self.list_a_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![
                        crate::models::FileEntry {
                            name: "a.txt".into(),
                            path: "/dir_a/a.txt".into(),
                            kind: crate::models::FileKind::File,
                            size: 5,
                            modified_unix: None,
                            permissions: None,
                        },
                        crate::models::FileEntry {
                            name: "dir_b".into(),
                            path: "/dir_a/dir_b".into(),
                            kind: crate::models::FileKind::Directory,
                            size: 0,
                            modified_unix: None,
                            permissions: None,
                        },
                    ])
                }
                "/dir_a/dir_b" => {
                    self.list_b_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![
                        crate::models::FileEntry {
                            name: "b.txt".into(),
                            path: "/dir_a/dir_b/b.txt".into(),
                            kind: crate::models::FileKind::File,
                            size: 5,
                            modified_unix: None,
                            permissions: None,
                        },
                        crate::models::FileEntry {
                            name: "back_to_a".into(),
                            path: "/dir_a/".into(),
                            kind: crate::models::FileKind::Directory,
                            size: 0,
                            modified_unix: None,
                            permissions: None,
                        },
                    ])
                }
                other => anyhow::bail!("unexpected path: {other}"),
            }
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            remote_path: &str,
            writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            use std::sync::atomic::Ordering;
            use tokio::io::AsyncWriteExt;
            let bytes: &[u8] = match remote_path {
                "/dir_a/a.txt" => {
                    self.dl_a_calls.fetch_add(1, Ordering::SeqCst);
                    b"alpha"
                }
                "/dir_a/dir_b/b.txt" => {
                    self.dl_b_calls.fetch_add(1, Ordering::SeqCst);
                    b"bravo"
                }
                other => anyhow::bail!("unexpected download path: {other}"),
            };
            writer.write_all(bytes).await?;
            writer.flush().await?;
            progress(bytes.len() as u64);
            Ok(())
        }
        async fn upload_stream(
            &self,
            _reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_download_entry_to_local_path_breaks_directory_symlink_cycles() {
        use std::sync::atomic::Ordering;

        let dst_dir = tempfile::tempdir().unwrap();
        let target_root = dst_dir.path().join("dir_a");

        let backend_impl = Arc::new(CyclicDirBackend {
            list_a_calls: std::sync::atomic::AtomicUsize::new(0),
            list_b_calls: std::sync::atomic::AtomicUsize::new(0),
            dl_a_calls: std::sync::atomic::AtomicUsize::new(0),
            dl_b_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let backend: Arc<dyn StorageBackend> = backend_impl.clone();
        let mgr = TransferManager::new(2);

        let root_entry = crate::models::FileEntry {
            name: "dir_a".into(),
            path: "/dir_a".into(),
            kind: crate::models::FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        };

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mgr.download_entry_to_local_path(backend, root_entry, &target_root, "Finder".into()),
        )
        .await
        .expect("cyclic directory crawl must terminate instead of looping forever");
        res.expect("cyclic directory download should succeed cleanly");

        assert_eq!(backend_impl.list_a_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend_impl.list_b_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend_impl.dl_a_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend_impl.dl_b_calls.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(target_root.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(
            std::fs::read(target_root.join("dir_b").join("b.txt")).unwrap(),
            b"bravo"
        );
        assert!(!target_root.join("dir_b").join("back_to_a").exists());
    }

    struct StalledListDirBackend {
        entered_tx: tokio::sync::watch::Sender<bool>,
    }

    #[async_trait::async_trait]
    impl StorageBackend for StalledListDirBackend {
        fn protocol_name(&self) -> &'static str {
            "StalledListDirMock"
        }
        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }
        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<crate::models::FileEntry>> {
            let _ = self.entered_tx.send(true);
            std::future::pending::<anyhow::Result<Vec<crate::models::FileEntry>>>().await
        }
        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn download_stream(
            &self,
            _remote_path: &str,
            _writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn upload_stream(
            &self,
            _reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: crate::storage::ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_download_entry_to_local_path_shutdown_aborts_stalled_list_dir_and_releases_backend()
    {
        let dst_dir = tempfile::tempdir().unwrap();
        let target_root = dst_dir.path().join("stalled_dir");
        let (entered_tx, mut entered_rx) = tokio::sync::watch::channel(false);

        let backend: Arc<dyn StorageBackend> = Arc::new(StalledListDirBackend { entered_tx });
        let mgr = TransferManager::new(2);
        let mgr_task = mgr.clone();
        let backend_task = backend.clone();

        let handle = tokio::spawn(async move {
            let entry = crate::models::FileEntry {
                name: "stalled_dir".into(),
                path: "/stalled_dir".into(),
                kind: crate::models::FileKind::Directory,
                size: 0,
                modified_unix: None,
                permissions: None,
            };
            mgr_task
                .download_entry_to_local_path(backend_task, entry, &target_root, "Finder".into())
                .await
        });

        entered_rx.wait_for(|entered| *entered).await.unwrap();
        assert!(Arc::strong_count(&backend) > 1);

        mgr.shutdown();

        let crawl_result = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("shutdown must immediately abort stalled list_dir crawl")
            .unwrap();
        assert!(crawl_result.is_err());

        for _ in 0..30 {
            if Arc::strong_count(&backend) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            Arc::strong_count(&backend),
            1,
            "shutdown must abort in-flight crawl and release StorageBackend Arc"
        );
    }
}
