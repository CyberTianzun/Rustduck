pub mod ftp;
pub mod gdrive;
pub mod local;
pub mod oauth;
pub mod onedrive;
pub mod proxy;
pub mod s3;
pub mod sftp;
pub mod smb;
pub mod webdav;

use crate::models::{FileEntry, ProtocolConfig};
use crate::storage::ftp::FtpBackend;
use crate::storage::gdrive::GoogleDriveBackend;
use crate::storage::onedrive::OneDriveBackend;
use crate::storage::s3::S3Backend;
use crate::storage::sftp::SftpBackend;
use crate::storage::smb::SmbBackend;
use crate::storage::webdav::WebDavBackend;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

pub type ProgressCallback = Arc<dyn Fn(u64) + Send + Sync>;
/// Called each time one item (file/object or directory) has been removed.
/// Argument is the increment (typically `1`).
pub type DeleteProgressCallback = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationCancelledError;

impl std::fmt::Display for OperationCancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Operation cancelled")
    }
}

impl std::error::Error for OperationCancelledError {}

pub fn is_operation_cancelled(err: &anyhow::Error) -> bool {
    err.downcast_ref::<OperationCancelledError>().is_some()
}

pub const S3_PRESIGN_15_MIN: u64 = 900;
pub const S3_PRESIGN_1_HOUR: u64 = 3_600;
pub const S3_PRESIGN_24_HOURS: u64 = 86_400;
pub const S3_PRESIGN_7_DAYS: u64 = 604_800;
pub const S3_PRESIGN_MAX_SECS: u64 = 604_800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteUrlKind {
    Default,
    S3Http,
    S3Uri,
    S3Presigned { expires_secs: u64 },
    SftpScp,
    SftpUrl,
    SmbUrl,
    SmbUnc,
}

const USERINFO_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Format a host or IP literal for URL authority placement, bracketing bare IPv6 literals.
pub fn format_host_for_url(host: &str) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
}

/// Percent-encode a URL userinfo component using the RFC 3986 unreserved character set.
pub fn encode_userinfo_component(raw: &str) -> String {
    percent_encoding::utf8_percent_encode(raw, USERINFO_ENCODE_SET).to_string()
}

#[async_trait::async_trait]
pub trait StorageBackend: Send + Sync {
    fn protocol_name(&self) -> &'static str;

    fn exported_secret(&self) -> Option<String> {
        None
    }

    fn build_item_url(
        &self,
        _entry: &FileEntry,
        _kind: RemoteUrlKind,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn connect_and_verify(&self) -> anyhow::Result<String>;

    async fn list_dir(&self, path: &str) -> anyhow::Result<Vec<FileEntry>>;

    async fn create_dir(&self, path: &str) -> anyhow::Result<()>;

    async fn rename(&self, from: &str, to: &str) -> anyhow::Result<()>;

    async fn remove(&self, path: &str, is_dir: bool) -> anyhow::Result<()>;

    async fn remove_with_progress(
        &self,
        path: &str,
        is_dir: bool,
        on_deleted: DeleteProgressCallback,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        if cancel.is_cancelled() {
            return Err(OperationCancelledError.into());
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(OperationCancelledError.into()),
            res = self.remove(path, is_dir) => {
                res?;
                on_deleted(1);
                Ok(())
            }
        }
    }

    async fn download_stream(
        &self,
        remote_path: &str,
        writer: &mut (dyn AsyncWrite + Unpin + Send),
        progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> anyhow::Result<()>;

    async fn upload_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
        total_size: Option<u64>,
        remote_path: &str,
        progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> anyhow::Result<()>;
}

pub fn create_backend(
    config: &ProtocolConfig,
    secret: &str,
) -> anyhow::Result<Arc<dyn StorageBackend>> {
    match config {
        ProtocolConfig::Sftp(c) => Ok(Arc::new(SftpBackend::new(c.clone(), secret.to_string())?)),
        ProtocolConfig::Ftp(c) => Ok(Arc::new(FtpBackend::new(c.clone(), secret.to_string())?)),
        ProtocolConfig::S3(c) => Ok(Arc::new(S3Backend::new(c.clone(), secret.to_string())?)),
        ProtocolConfig::Smb(c) => Ok(Arc::new(SmbBackend::new(c.clone(), secret.to_string())?)),
        ProtocolConfig::WebDav(c) => {
            Ok(Arc::new(WebDavBackend::new(c.clone(), secret.to_string())?))
        }
        ProtocolConfig::GoogleDrive(c) => Ok(Arc::new(GoogleDriveBackend::new(
            c.clone(),
            secret.to_string(),
        )?)),
        ProtocolConfig::OneDrive(c) => Ok(Arc::new(OneDriveBackend::new(
            c.clone(),
            secret.to_string(),
        )?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_host_and_userinfo_formatting_handles_ipv6_and_special_chars() {
        assert_eq!(format_host_for_url("example.com"), "example.com");
        assert_eq!(format_host_for_url("  example.com  "), "example.com");
        assert_eq!(format_host_for_url("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(format_host_for_url("[2001:db8::1]"), "[2001:db8::1]");

        assert_eq!(encode_userinfo_component("alice@corp"), "alice%40corp");
        assert_eq!(encode_userinfo_component("john doe"), "john%20doe");
        assert_eq!(encode_userinfo_component("a-b.c_d~1"), "a-b.c_d~1");

        assert_eq!(S3_PRESIGN_15_MIN, 900);
        assert_eq!(S3_PRESIGN_1_HOUR, 3_600);
        assert_eq!(S3_PRESIGN_24_HOURS, 86_400);
        assert_eq!(S3_PRESIGN_7_DAYS, 604_800);
        assert_eq!(S3_PRESIGN_MAX_SECS, 604_800);
    }

    struct DelayedRemoveBackend {
        delay: std::time::Duration,
        remove_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl StorageBackend for DelayedRemoveBackend {
        fn protocol_name(&self) -> &'static str {
            "Mock"
        }

        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("/".to_string())
        }

        async fn list_dir(&self, _path: &str) -> anyhow::Result<Vec<FileEntry>> {
            Ok(Vec::new())
        }

        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            self.remove_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            Ok(())
        }

        async fn download_stream(
            &self,
            _remote_path: &str,
            _writer: &mut (dyn AsyncWrite + Unpin + Send),
            _progress: ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn upload_stream(
            &self,
            _reader: &mut (dyn AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_default_remove_with_progress_reports_one_on_success() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let backend = DelayedRemoveBackend {
            delay: std::time::Duration::ZERO,
            remove_calls: calls.clone(),
        };
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();

        backend
            .remove_with_progress(
                "/file.txt",
                false,
                Arc::new(move |n| {
                    deleted_cb.fetch_add(n, Ordering::SeqCst);
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_default_remove_with_progress_rejects_precancelled_token_without_calling_remove() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let backend = DelayedRemoveBackend {
            delay: std::time::Duration::ZERO,
            remove_calls: calls.clone(),
        };
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err = backend
            .remove_with_progress(
                "/file.txt",
                false,
                Arc::new(move |n| {
                    deleted_cb.fetch_add(n, Ordering::SeqCst);
                }),
                cancel,
            )
            .await
            .unwrap_err();

        assert!(is_operation_cancelled(&err), "expected OperationCancelledError, got: {err:#}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(deleted.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_default_remove_with_progress_aborts_inflight_remove_on_cancel() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let backend = DelayedRemoveBackend {
            delay: std::time::Duration::from_secs(5),
            remove_calls: calls.clone(),
        };
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel_trigger.cancel();
        });

        let started = std::time::Instant::now();
        let err = backend
            .remove_with_progress(
                "/slow-dir",
                true,
                Arc::new(move |n| {
                    deleted_cb.fetch_add(n, Ordering::SeqCst);
                }),
                cancel,
            )
            .await
            .unwrap_err();

        assert!(is_operation_cancelled(&err), "expected OperationCancelledError, got: {err:#}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "expected prompt cancellation, took {:?}",
            started.elapsed()
        );
        assert_eq!(deleted.load(Ordering::SeqCst), 0);
    }
}
