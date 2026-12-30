use crate::models::{FileEntry, FileKind};
use crate::storage::{
    DeleteProgressCallback, OperationCancelledError, ProgressCallback, StorageBackend,
};
use anyhow::{anyhow, Context};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[cfg_attr(not(windows), allow(dead_code))]
fn is_name_surrogate_reparse_tag(tag: u32) -> bool {
    // WinNT IsReparseTagNameSurrogate(tag): bit 29 (0x2000_0000) is set for
    // symlinks (0xA000_000C) and mount points / junctions (0xA000_0003), and
    // clear for cloud files (0x9000_001A), WOF (0x8000_0017), Dedup, etc.
    (tag & 0x2000_0000) != 0
}

#[cfg(windows)]
fn read_windows_reparse_tag(path: &Path) -> std::io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    use windows::core::PCWSTR;

    // FindFirstFileW fails on trailing path separators except drive roots (e.g. `C:\`).
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    while wide.len() > 3 && matches!(wide.last().copied(), Some(0x005C | 0x002F)) {
        wide.pop();
    }
    wide.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data) }
        .map_err(|e| std::io::Error::other(format!("FindFirstFileW failed: {e}")))?;
    let _ = unsafe { FindClose(handle) };
    Ok(data.dwReserved0)
}

async fn is_name_surrogate_link(path: &Path, meta: &std::fs::Metadata) -> anyhow::Result<bool> {
    if meta.file_type().is_symlink() {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            let owned = path.to_path_buf();
            let tag = tokio::task::spawn_blocking(move || read_windows_reparse_tag(&owned))
                .await
                .map_err(|e| anyhow!("Reparse tag inspection task failed: {e}"))?
                .with_context(|| {
                    format!(
                        "Failed to inspect Windows reparse tag for {}",
                        path.display()
                    )
                })?;
            return Ok(is_name_surrogate_reparse_tag(tag));
        }
    }
    let _ = path;
    Ok(false)
}

async fn remove_symlink_or_reparse_point(
    path: &Path,
    meta: &std::fs::Metadata,
) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        if meta.is_dir() {
            return tokio::fs::remove_dir(path)
                .await
                .with_context(|| format!("Failed to remove directory symlink: {}", path.display()));
        }
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                tokio::fs::remove_dir(path).await.with_context(|| {
                    format!("Failed to remove symlink: {}", path.display())
                })
            }
            Err(err) => Err(err)
                .with_context(|| format!("Failed to remove symlink: {}", path.display())),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        tokio::fs::remove_file(path)
            .await
            .with_context(|| format!("Failed to remove symlink: {}", path.display()))
    }
}

#[derive(Debug, Default, Clone)]
pub struct LocalFileSystem;

impl LocalFileSystem {
    pub fn new() -> Self {
        Self
    }

    pub fn initial_local_dir() -> String {
        dirs::home_dir()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" }))
            .to_string_lossy()
            .to_string()
    }
}

#[async_trait::async_trait]
impl StorageBackend for LocalFileSystem {
    fn protocol_name(&self) -> &'static str {
        "Local"
    }

    async fn connect_and_verify(&self) -> anyhow::Result<String> {
        Ok(Self::initial_local_dir())
    }

    async fn list_dir(&self, path: &str) -> anyhow::Result<Vec<FileEntry>> {
        let trimmed = path.trim();
        #[cfg(target_os = "windows")]
        if trimmed.is_empty() || trimmed == "/" || trimmed == "\\" {
            let mut drives = Vec::new();
            for letter in b'A'..=b'Z' {
                let drive = format!("{}:\\", letter as char);
                if std::path::Path::new(&drive).exists() {
                    drives.push(FileEntry {
                        name: drive.clone(),
                        path: drive,
                        kind: FileKind::Directory,
                        size: 0,
                        modified_unix: None,
                        permissions: None,
                    });
                }
            }
            return Ok(drives);
        }

        let target = if trimmed.is_empty() { "/" } else { trimmed };
        let mut dir = tokio::fs::read_dir(target)
            .await
            .with_context(|| format!("Failed to read local directory: {target}"))?;

        let mut entries = Vec::new();
        while let Some(entry) = dir.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            let entry_path = entry.path().to_string_lossy().to_string();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let kind = if meta.is_dir() {
                FileKind::Directory
            } else {
                FileKind::File
            };
            let modified_unix = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let permissions = Some(if meta.permissions().readonly() {
                "r--r--r--".to_string()
            } else {
                "rw-rw-rw-".to_string()
            });

            entries.push(FileEntry {
                name,
                path: entry_path,
                kind,
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified_unix,
                permissions,
            });
        }
        Ok(entries)
    }

    async fn create_dir(&self, path: &str) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(path)
            .await
            .with_context(|| format!("Failed to create directory: {path}"))
    }

    async fn rename(&self, from: &str, to: &str) -> anyhow::Result<()> {
        tokio::fs::rename(from, to)
            .await
            .with_context(|| format!("Failed to rename {from} to {to}"))
    }

    async fn remove(&self, path: &str, is_dir: bool) -> anyhow::Result<()> {
        self.remove_with_progress(path, is_dir, Arc::new(|_| {}), CancellationToken::new())
            .await
    }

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
        let root_path = PathBuf::from(path);
        let root_meta = tokio::fs::symlink_metadata(&root_path)
            .await
            .with_context(|| format!("Failed to inspect local path: {path}"))?;

        if is_name_surrogate_link(&root_path, &root_meta).await? {
            remove_symlink_or_reparse_point(&root_path, &root_meta).await?;
            on_deleted(1);
            return Ok(());
        }

        if !is_dir {
            tokio::fs::remove_file(&root_path)
                .await
                .with_context(|| format!("Failed to remove file: {path}"))?;
            on_deleted(1);
            return Ok(());
        }

        let mut stack: Vec<(PathBuf, bool)> = vec![(root_path, false)];
        while let Some((cur_dir, listed)) = stack.pop() {
            if cancel.is_cancelled() {
                return Err(OperationCancelledError.into());
            }
            if !listed {
                stack.push((cur_dir.clone(), true));
                let mut reader = tokio::fs::read_dir(&cur_dir)
                    .await
                    .with_context(|| format!("Failed to read directory: {}", cur_dir.display()))?;
                while let Some(entry) = reader.next_entry().await.with_context(|| {
                    format!("Failed to iterate directory: {}", cur_dir.display())
                })? {
                    if cancel.is_cancelled() {
                        return Err(OperationCancelledError.into());
                    }
                    let child_path = entry.path();
                    let child_meta =
                        tokio::fs::symlink_metadata(&child_path).await.with_context(|| {
                            format!("Failed to inspect path: {}", child_path.display())
                        })?;
                    if is_name_surrogate_link(&child_path, &child_meta).await? {
                        remove_symlink_or_reparse_point(&child_path, &child_meta).await?;
                        on_deleted(1);
                    } else if child_meta.is_dir() {
                        stack.push((child_path, false));
                    } else {
                        tokio::fs::remove_file(&child_path).await.with_context(|| {
                            format!("Failed to remove file: {}", child_path.display())
                        })?;
                        on_deleted(1);
                    }
                }
            } else {
                tokio::fs::remove_dir(&cur_dir).await.with_context(|| {
                    format!("Failed to remove directory: {}", cur_dir.display())
                })?;
                on_deleted(1);
            }
        }
        Ok(())
    }

    async fn download_stream(
        &self,
        remote_path: &str,
        writer: &mut (dyn AsyncWrite + Unpin + Send),
        progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        if cancel.is_cancelled() {
            return Err(anyhow!("Transfer cancelled"));
        }
        let mut file = tokio::fs::File::open(remote_path)
            .await
            .with_context(|| format!("Failed to open local file for reading: {remote_path}"))?;

        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(anyhow!("Transfer cancelled"));
            }
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n]).await?;
            total += n as u64;
            progress(total);
        }
        writer.flush().await?;
        Ok(())
    }

    async fn upload_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
        _total_size: Option<u64>,
        remote_path: &str,
        progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        if cancel.is_cancelled() {
            return Err(anyhow!("Transfer cancelled"));
        }
        if let Some(parent) = std::path::Path::new(remote_path).parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        let mut file = tokio::fs::File::create(remote_path)
            .await
            .with_context(|| format!("Failed to create local file: {remote_path}"))?;

        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(anyhow!("Transfer cancelled"));
            }
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).await?;
            total += n as u64;
            progress(total);
        }
        file.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn test_local_fs_crud_and_streaming_with_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let fs = LocalFileSystem::new();

        let sub = format!("{}/ sub_folder", root);
        fs.create_dir(&sub).await.unwrap();
        let entries = fs.list_dir(&root).await.unwrap();
        assert_eq!(entries.len(), 1);

        let file_path = format!("{}/payload.bin", sub);
        let data = vec![42u8; 128 * 1024];
        let reported = Arc::new(AtomicU64::new(0));
        let reported_clone = reported.clone();
        let mut reader = std::io::Cursor::new(data.clone());

        fs.upload_stream(
            &mut reader,
            Some(data.len() as u64),
            &file_path,
            Arc::new(move |bytes| {
                reported_clone.store(bytes, Ordering::SeqCst);
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(reported.load(Ordering::SeqCst), data.len() as u64);

        // Verify mid-stream cancellation aborts promptly
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut sink = Vec::new();
        let err = fs
            .download_stream(&file_path, &mut sink, Arc::new(|_| {}), cancel)
            .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn test_local_remove_with_progress_counts_nested_files_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let sub = target.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), b"a").unwrap();
        std::fs::write(sub.join("b.txt"), b"b").unwrap();
        std::fs::write(target.join("c.txt"), b"c").unwrap();

        let fs = LocalFileSystem::new();
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();

        fs.remove_with_progress(
            &target.to_string_lossy(),
            true,
            Arc::new(move |n| {
                deleted_cb.fetch_add(n, Ordering::SeqCst);
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(!target.exists(), "target directory should be removed");
        assert_eq!(deleted.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn test_local_remove_with_progress_stops_midway_on_cancel() {
        use crate::storage::is_operation_cancelled;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("f1.txt"), b"1").unwrap();
        std::fs::write(target.join("f2.txt"), b"2").unwrap();
        std::fs::write(target.join("f3.txt"), b"3").unwrap();

        let fs = LocalFileSystem::new();
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();
        let cancel = CancellationToken::new();
        let cancel_cb = cancel.clone();

        let err = fs
            .remove_with_progress(
                &target.to_string_lossy(),
                true,
                Arc::new(move |n| {
                    deleted_cb.fetch_add(n, Ordering::SeqCst);
                    cancel_cb.cancel();
                }),
                cancel,
            )
            .await
            .unwrap_err();

        assert!(is_operation_cancelled(&err), "expected cancel err, got: {err:#}");
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
        assert!(target.exists(), "target dir should still exist after mid-way cancel");
        let remaining = std::fs::read_dir(&target).unwrap().count();
        assert_eq!(remaining, 2, "two sibling files must remain untouched");
    }

    #[tokio::test]
    async fn test_local_remove_with_progress_does_not_follow_directory_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let external = dir.path().join("external");
        let keep_file = external.join("keep.txt");
        let target = dir.path().join("target");
        let link = target.join("link_to_external");
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(&keep_file, b"important").unwrap();
        std::fs::create_dir_all(&target).unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, &link).unwrap();

        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&external, &link).is_err() {
                let status = std::process::Command::new("cmd")
                    .args([
                        "/C",
                        "mklink",
                        "/J",
                        &link.to_string_lossy(),
                        &external.to_string_lossy(),
                    ])
                    .status()
                    .expect("failed to invoke mklink /J");
                assert!(status.success(), "mklink /J failed with status {status}");
            }
        }

        let fs = LocalFileSystem::new();
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();

        fs.remove_with_progress(
            &target.to_string_lossy(),
            true,
            Arc::new(move |n| {
                deleted_cb.fetch_add(n, Ordering::SeqCst);
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(!target.exists(), "target directory should be removed");
        assert!(
            keep_file.exists(),
            "file inside symlink/junction target MUST NOT be deleted!"
        );
        assert_eq!(deleted.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_is_name_surrogate_reparse_tag_distinguishes_symlinks_junctions_from_cloud_files() {
        // Name-surrogate tags MUST be treated as non-traversable links
        assert!(is_name_surrogate_reparse_tag(0xA000_000C)); // IO_REPARSE_TAG_SYMLINK
        assert!(is_name_surrogate_reparse_tag(0xA000_0003)); // IO_REPARSE_TAG_MOUNT_POINT (junction)

        // Non-surrogate reparse tags (OneDrive Cloud Files, WOF, Dedup) MUST be traversed normally
        assert!(!is_name_surrogate_reparse_tag(0x9000_001A)); // IO_REPARSE_TAG_CLOUD
        assert!(!is_name_surrogate_reparse_tag(0x9000_101A)); // IO_REPARSE_TAG_CLOUD_1
        assert!(!is_name_surrogate_reparse_tag(0x8000_0017)); // IO_REPARSE_TAG_WOF
        assert!(!is_name_surrogate_reparse_tag(0x8000_0013)); // IO_REPARSE_TAG_DEDUP

        #[cfg(windows)]
        {
            let dir = tempfile::tempdir().unwrap();
            let external = dir.path().join("external");
            let link = dir.path().join("junction_link");
            std::fs::create_dir_all(&external).unwrap();
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &external.to_string_lossy(),
                ])
                .status()
                .expect("failed to invoke mklink /J");
            assert!(status.success(), "mklink /J failed");

            let tag = read_windows_reparse_tag(&link).unwrap();
            assert_eq!(tag, 0xA000_0003, "expected IO_REPARSE_TAG_MOUNT_POINT");
            assert!(is_name_surrogate_reparse_tag(tag));
        }
    }

    #[tokio::test]
    async fn test_local_remove_with_progress_rejects_directory_when_is_dir_false() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real_dir");
        let nested = target.join("nested.txt");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(&nested, b"do not wipe").unwrap();

        let fs = LocalFileSystem::new();
        let deleted = Arc::new(AtomicU64::new(0));
        let deleted_cb = deleted.clone();

        let res = fs
            .remove_with_progress(
                &target.to_string_lossy(),
                false,
                Arc::new(move |n| {
                    deleted_cb.fetch_add(n, Ordering::SeqCst);
                }),
                CancellationToken::new(),
            )
            .await;

        assert!(
            res.is_err(),
            "remove_with_progress(dir, is_dir=false) must refuse to recursively delete a directory"
        );
        assert_eq!(deleted.load(Ordering::SeqCst), 0);
        assert!(nested.exists(), "nested file must remain intact");
    }
}
