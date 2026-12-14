pub mod fallback;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "windows")]
pub mod windows_dnd;

use crate::i18n::I18n;
use crate::models::{FileEntry, FileKind, ProtocolKind, format_bytes};
use crate::services::transfer_manager::TransferManager;
use crate::storage::{
    RemoteUrlKind, S3_PRESIGN_1_HOUR, S3_PRESIGN_7_DAYS, S3_PRESIGN_15_MIN, S3_PRESIGN_24_HOURS,
    StorageBackend,
};
use crate::ui::file_pane::{SortColumn, format_modified_time, join_local_or_remote};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
use fallback::PlatformHost;
#[cfg(target_os = "macos")]
use macos::PlatformHost;
#[cfg(target_os = "windows")]
use windows::PlatformHost;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeContextMenuAction {
    TransferSelected,
    OpenSelected,
    RenameSelected,
    NewFolder,
    DeleteSelected,
    CopySelectedPath,
    CopyRemoteUrl(RemoteUrlKind),
    Refresh,
    RevealInShell,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativePaneEvent {
    SelectionChanged {
        is_local: bool,
        selected_paths: Vec<String>,
    },
    ActivateEntry {
        is_local: bool,
        entry: FileEntry,
    },
    NavigateUp {
        is_local: bool,
    },
    /// Esc pressed in the list: abort the pane's in-flight directory load.
    CancelPending {
        is_local: bool,
    },
    SortChanged {
        is_local: bool,
        column: SortColumn,
    },
    InlineRenameCommitted {
        is_local: bool,
        original_path: String,
        new_name: String,
    },
    ContextMenuCommand {
        is_local: bool,
        action: NativeContextMenuAction,
    },
    FilesDropped {
        target_is_local: bool,
        source_paths: Vec<String>,
        target_dir_override: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRowViewModel {
    pub name: String,
    pub path: String,
    pub modified_text: String,
    pub size_text: String,
    pub is_dir: bool,
    pub is_bucket: bool,
    pub is_parent_row: bool,
    pub extension: String,
}

#[derive(Clone)]
pub struct RemoteDragContext {
    pub backend: Arc<dyn StorageBackend>,
    pub transfer_manager: TransferManager,
}

impl std::fmt::Debug for RemoteDragContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteDragContext { .. }")
    }
}

#[derive(Debug, Clone)]
pub struct NativePaneSnapshot {
    pub tab_idx: usize,
    pub is_local: bool,
    pub remote_protocol: Option<crate::models::ProtocolKind>,
    pub remote_drag_ctx: Option<RemoteDragContext>,
    pub current_path: String,
    pub bounds_px: (i32, i32, i32, i32),
    pub scale_factor: f32,
    pub visible: bool,
    pub is_dark: bool,
    pub sort_col: SortColumn,
    pub sort_ascending: bool,
    pub has_parent: bool,
    pub entries_revision: u64,
    pub rows: Arc<Vec<NativeRowViewModel>>,
    pub entries: Arc<Vec<FileEntry>>,
    pub selected_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyUrlMenuEntry {
    Action {
        label: String,
        kind: RemoteUrlKind,
        enabled: bool,
    },
    Separator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyUrlMenuSpec {
    Single {
        label: String,
        kind: RemoteUrlKind,
        enabled: bool,
    },
    Submenu {
        label: String,
        enabled: bool,
        items: Vec<CopyUrlMenuEntry>,
    },
}

/// Resolves `selected_paths` against `entries` in selection order, ignoring unknown paths.
pub fn resolve_selected_entries<'a>(
    selected_paths: &[String],
    entries: &'a [FileEntry],
) -> Vec<&'a FileEntry> {
    if selected_paths.is_empty() || entries.is_empty() {
        return Vec::new();
    }
    let mut by_path = HashMap::with_capacity(entries.len());
    for entry in entries {
        by_path.entry(entry.path.as_str()).or_insert(entry);
    }
    selected_paths
        .iter()
        .filter_map(|path| by_path.get(path.as_str()).copied())
        .collect()
}

/// Builds a declarative "Copy URL" context menu model for the given remote protocol and selection.
pub fn build_copy_url_menu_spec(
    protocol: ProtocolKind,
    selected_entries: &[&FileEntry],
    t: I18n,
) -> CopyUrlMenuSpec {
    let has_selection = !selected_entries.is_empty();
    let all_files =
        has_selection && selected_entries.iter().all(|e| matches!(e.kind, FileKind::File));

    match protocol {
        ProtocolKind::S3 => {
            let mut items = vec![
                CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_s3_http_url().to_string(),
                    kind: RemoteUrlKind::S3Http,
                    enabled: has_selection,
                },
                CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_s3_uri().to_string(),
                    kind: RemoteUrlKind::S3Uri,
                    enabled: has_selection,
                },
                CopyUrlMenuEntry::Separator,
            ];
            for expires_secs in [
                S3_PRESIGN_15_MIN,
                S3_PRESIGN_1_HOUR,
                S3_PRESIGN_24_HOURS,
                S3_PRESIGN_7_DAYS,
            ] {
                items.push(CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_s3_presigned(expires_secs),
                    kind: RemoteUrlKind::S3Presigned { expires_secs },
                    enabled: all_files,
                });
            }
            CopyUrlMenuSpec::Submenu {
                label: t.ctx_copy_url().to_string(),
                enabled: has_selection,
                items,
            }
        }
        ProtocolKind::Sftp => CopyUrlMenuSpec::Submenu {
            label: t.ctx_copy_url().to_string(),
            enabled: has_selection,
            items: vec![
                CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_sftp_scp_path().to_string(),
                    kind: RemoteUrlKind::SftpScp,
                    enabled: has_selection,
                },
                CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_sftp_url().to_string(),
                    kind: RemoteUrlKind::SftpUrl,
                    enabled: has_selection,
                },
            ],
        },
        ProtocolKind::Smb => CopyUrlMenuSpec::Submenu {
            label: t.ctx_copy_url().to_string(),
            enabled: has_selection,
            items: vec![
                CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_smb_url().to_string(),
                    kind: RemoteUrlKind::SmbUrl,
                    enabled: has_selection,
                },
                CopyUrlMenuEntry::Action {
                    label: t.ctx_copy_smb_unc_path().to_string(),
                    kind: RemoteUrlKind::SmbUnc,
                    enabled: has_selection,
                },
            ],
        },
        ProtocolKind::Ftp
        | ProtocolKind::WebDav
        | ProtocolKind::GoogleDrive
        | ProtocolKind::OneDrive => CopyUrlMenuSpec::Single {
            label: t.ctx_copy_url().to_string(),
            kind: RemoteUrlKind::Default,
            enabled: has_selection,
        },
    }
}

/// Encodes a supported menu [`RemoteUrlKind`] preset into a native menu tag (`100..=110`), or `-1` if unsupported.
pub fn remote_url_kind_to_menu_tag(kind: RemoteUrlKind) -> isize {
    match kind {
        RemoteUrlKind::Default => 100,
        RemoteUrlKind::S3Http => 101,
        RemoteUrlKind::S3Uri => 102,
        RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_15_MIN,
        } => 103,
        RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_1_HOUR,
        } => 104,
        RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_24_HOURS,
        } => 105,
        RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_7_DAYS,
        } => 106,
        RemoteUrlKind::S3Presigned { .. } => -1,
        RemoteUrlKind::SftpScp => 107,
        RemoteUrlKind::SftpUrl => 108,
        RemoteUrlKind::SmbUrl => 109,
        RemoteUrlKind::SmbUnc => 110,
    }
}

/// Decodes a native menu tag (`100..=110`) back into its [`RemoteUrlKind`].
pub fn menu_tag_to_remote_url_kind(tag: isize) -> Option<RemoteUrlKind> {
    match tag {
        100 => Some(RemoteUrlKind::Default),
        101 => Some(RemoteUrlKind::S3Http),
        102 => Some(RemoteUrlKind::S3Uri),
        103 => Some(RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_15_MIN,
        }),
        104 => Some(RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_1_HOUR,
        }),
        105 => Some(RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_24_HOURS,
        }),
        106 => Some(RemoteUrlKind::S3Presigned {
            expires_secs: S3_PRESIGN_7_DAYS,
        }),
        107 => Some(RemoteUrlKind::SftpScp),
        108 => Some(RemoteUrlKind::SftpUrl),
        109 => Some(RemoteUrlKind::SmbUrl),
        110 => Some(RemoteUrlKind::SmbUnc),
        _ => None,
    }
}

pub fn build_native_row_models(
    entries: &[FileEntry],
    has_parent: bool,
    parent_label: &str,
) -> Vec<NativeRowViewModel> {
    let mut rows = Vec::with_capacity(entries.len() + usize::from(has_parent));
    if has_parent {
        rows.push(NativeRowViewModel {
            name: parent_label.to_string(),
            path: "..".to_string(),
            modified_text: String::new(),
            size_text: String::new(),
            is_dir: true,
            is_bucket: false,
            is_parent_row: true,
            extension: String::new(),
        });
    }

    for entry in entries {
        let is_dir = entry.kind.is_dir_like();
        let is_bucket = matches!(entry.kind, FileKind::Bucket);
        let size_text = if is_dir {
            "--".to_string()
        } else {
            format_bytes(entry.size)
        };
        let modified_text = format_modified_time(entry.modified_unix);
        let extension = if is_dir {
            String::new()
        } else {
            Path::new(&entry.name)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
        };

        rows.push(NativeRowViewModel {
            name: entry.name.clone(),
            path: entry.path.clone(),
            modified_text,
            size_text,
            is_dir,
            is_bucket,
            is_parent_row: false,
            extension,
        });
    }

    rows
}

pub fn map_row_index_to_entry(
    row_idx: usize,
    has_parent: bool,
    entries: &[FileEntry],
) -> Option<Result<&FileEntry, ()>> {
    if has_parent {
        if row_idx == 0 {
            Some(Err(()))
        } else {
            entries.get(row_idx - 1).map(Ok)
        }
    } else {
        entries.get(row_idx).map(Ok)
    }
}

pub fn resolve_drop_destination_dir(
    current_dir: &str,
    hovered_entry: Option<&FileEntry>,
    is_local: bool,
) -> String {
    if let Some(entry) = hovered_entry {
        if entry.kind.is_dir_like() {
            if !entry.path.trim().is_empty() {
                return entry.path.clone();
            }
            return join_local_or_remote(current_dir, &entry.name, is_local);
        }
    }
    current_dir.to_string()
}

/// Sanitizes a single remote entry name into a safe OS file/directory component for external drag-out.
pub fn sanitize_external_drag_component(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }

    let scrubbed: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_control()
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .collect();

    let cleaned = scrubbed.trim_end_matches(['.', ' ']);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

/// Returns `true` when the pane is positioned at a virtual root that cannot accept direct drops
/// without hovering a subdirectory or bucket (Windows local drive list `"/"` or S3 all-buckets root).
pub fn is_unwritable_pane_root(
    is_local: bool,
    is_windows_os: bool,
    current_path: &str,
    remote_protocol: Option<ProtocolKind>,
    entries: &[FileEntry],
) -> bool {
    (is_local && is_windows_os && current_path.trim() == "/")
        || (!is_local
            && remote_protocol == Some(ProtocolKind::S3)
            && entries.iter().any(|e| matches!(e.kind, FileKind::Bucket)))
}

/// Returns whether a native pane should accept an incoming drag-and-drop operation.
pub fn can_accept_pane_drop(
    target_is_local: bool,
    source_is_local: Option<bool>,
    has_external_files: bool,
    is_unwritable_root: bool,
    hovered_entry: Option<&FileEntry>,
) -> bool {
    match source_is_local {
        Some(src_local) if src_local == target_is_local => return false,
        Some(_) => {}
        None => {
            if target_is_local || !has_external_files {
                return false;
            }
        }
    }
    if is_unwritable_root {
        return hovered_entry.is_some_and(|e| e.kind.is_dir_like());
    }
    true
}

/// Extracts a concise leaf folder name (or root path such as `"C:\"` or `"/"`) for drop feedback.
pub fn format_drop_target_label(dest_dir: &str) -> String {
    let trimmed = dest_dir.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return trimmed.to_string();
    }

    let bytes = trimmed.as_bytes();
    if (bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return trimmed.to_string();
    }

    let without_trailing = trimmed.trim_end_matches(['/', '\\']);
    if without_trailing.is_empty() {
        return "/".to_string();
    }
    let wb = without_trailing.as_bytes();
    if wb.len() == 2 && wb[0].is_ascii_alphabetic() && wb[1] == b':' {
        return format!("{without_trailing}\\");
    }

    without_trailing
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

pub fn should_commit_inline_rename(original_name: &str, edited_text: &str) -> Option<String> {
    let trimmed = edited_text.trim();
    if trimmed.is_empty() || trimmed == original_name {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn resolve_inline_rename_entry<'a>(
    tracked_path: Option<&str>,
    fallback_row: Option<usize>,
    has_parent: bool,
    entries: &'a [FileEntry],
) -> Option<&'a FileEntry> {
    if let Some(target_path) = tracked_path {
        if !target_path.is_empty() {
            return entries.iter().find(|e| e.path == target_path);
        }
    }
    let row_idx = fallback_row?;
    match map_row_index_to_entry(row_idx, has_parent, entries) {
        Some(Ok(entry)) => Some(entry),
        _ => None,
    }
}

pub const MACOS_NS_NOT_FOUND: usize = isize::MAX as usize;
pub const MAX_SAFE_PANE_POINTS: f32 = 16_384.0;
pub const MAX_SAFE_PANE_DEVICE_PX: i32 = 65_536;

pub fn collect_paths_from_index_set<F>(
    rows: &[NativeRowViewModel],
    first_index: usize,
    mut next_index: F,
) -> Vec<String>
where
    F: FnMut(usize) -> usize,
{
    let mut out = Vec::new();
    let mut cur = first_index;
    let mut steps = 0usize;
    let max_steps = rows.len();
    while cur < rows.len() && cur != MACOS_NS_NOT_FOUND && cur != usize::MAX && steps < max_steps {
        if let Some(r) = rows.get(cur) {
            if !r.is_parent_row {
                out.push(r.path.clone());
            }
        }
        let next = next_index(cur);
        if next <= cur {
            break;
        }
        cur = next;
        steps += 1;
    }
    out
}

pub fn sanitize_pane_bounds_px(
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    viewport_width: f32,
    viewport_height: f32,
    scale_factor: f32,
) -> Option<(i32, i32, i32, i32)> {
    if !origin_x.is_finite()
        || !origin_y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || !viewport_width.is_finite()
        || !viewport_height.is_finite()
        || !scale_factor.is_finite()
        || width <= 0.0
        || height <= 0.0
        || viewport_width <= 0.0
        || viewport_height <= 0.0
    {
        return None;
    }

    let scale = scale_factor.clamp(0.5, 8.0);
    let max_vp_w = viewport_width.min(MAX_SAFE_PANE_POINTS);
    let max_vp_h = viewport_height.min(MAX_SAFE_PANE_POINTS);

    let left = origin_x.clamp(0.0, max_vp_w);
    let top = origin_y.clamp(0.0, max_vp_h);
    let right = (origin_x + width).clamp(left, max_vp_w);
    let bottom = (origin_y + height).clamp(top, max_vp_h);

    let clamped_w = right - left;
    let clamped_h = bottom - top;
    if clamped_w < 1.0 || clamped_h < 1.0 {
        return None;
    }

    let x_px = (left * scale).round() as i32;
    let y_px = (top * scale).round() as i32;
    let w_px = ((clamped_w * scale).round() as i32).clamp(1, MAX_SAFE_PANE_DEVICE_PX);
    let h_px = ((clamped_h * scale).round() as i32).clamp(1, MAX_SAFE_PANE_DEVICE_PX);
    Some((x_px, y_px, w_px, h_px))
}

pub fn compute_pane_visibility(
    is_connected: bool,
    settings_open: bool,
    width: i32,
    height: i32,
) -> bool {
    is_connected
        && !settings_open
        && (1..=MAX_SAFE_PANE_DEVICE_PX).contains(&width)
        && (1..=MAX_SAFE_PANE_DEVICE_PX).contains(&height)
}

pub fn compute_appkit_frame(
    bounds_px: (i32, i32, i32, i32),
    scale_factor: f32,
    parent_height_pts: f64,
    is_flipped: bool,
) -> (f64, f64, f64, f64) {
    let scale = if scale_factor.is_finite() {
        scale_factor.clamp(0.5, 8.0) as f64
    } else {
        1.0
    };
    let max_pts = MAX_SAFE_PANE_POINTS as f64;
    let safe_parent_h = if parent_height_pts.is_finite() && parent_height_pts > 0.0 {
        parent_height_pts.min(max_pts)
    } else {
        max_pts
    };
    let x = ((bounds_px.0.max(0) as f64) / scale).clamp(0.0, max_pts);
    let top_y = ((bounds_px.1.max(0) as f64) / scale).clamp(0.0, safe_parent_h);
    let raw_w = ((bounds_px.2.clamp(1, MAX_SAFE_PANE_DEVICE_PX)) as f64) / scale;
    let raw_h = ((bounds_px.3.clamp(1, MAX_SAFE_PANE_DEVICE_PX)) as f64) / scale;
    let w = raw_w.clamp(1.0, (max_pts - x).max(1.0));
    let h = raw_h.clamp(1.0, (safe_parent_h - top_y).max(1.0));
    let y = if is_flipped {
        top_y
    } else {
        (safe_parent_h - (top_y + h)).max(0.0)
    };
    (x, y, w, h)
}

#[derive(Default)]
pub(crate) struct NativeEventSink {
    events: Vec<NativePaneEvent>,
    wakeup_senders: Vec<UnboundedSender<()>>,
}

impl NativeEventSink {
    pub(crate) fn push(&mut self, event: NativePaneEvent) {
        self.events.push(event);
        self.wakeup_senders
            .retain(|tx| tx.unbounded_send(()).is_ok());
    }

    pub(crate) fn drain(&mut self) -> Vec<NativePaneEvent> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn subscribe(&mut self) -> UnboundedReceiver<()> {
        let (tx, rx) = unbounded();
        self.wakeup_senders.push(tx);
        rx
    }

    pub(crate) fn close(&mut self) {
        self.events.clear();
        self.wakeup_senders.clear();
    }
}

#[derive(Default)]
pub struct NativeFileListHost {
    inner: PlatformHost,
}

impl NativeFileListHost {
    pub fn new() -> Self {
        Self {
            inner: PlatformHost::new(),
        }
    }

    pub fn sync_pane(&self, window: &gpui_kit::Window, snapshot: &NativePaneSnapshot) {
        self.inner.sync_pane(window, snapshot);
    }

    pub fn hide_all(&self) {
        self.inner.hide_all();
    }

    pub fn teardown(&self) {
        self.inner.teardown();
    }

    pub fn drain_events(&self) -> Vec<NativePaneEvent> {
        self.inner.drain_events()
    }

    pub fn subscribe_wakeup(&self) -> UnboundedReceiver<()> {
        self.inner.subscribe_wakeup()
    }

    pub fn push_event(&self, event: NativePaneEvent) {
        self.inner.push_event(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FileEntry, FileKind};

    fn sample_entries() -> Vec<FileEntry> {
        vec![
            FileEntry {
                name: "docs".into(),
                path: "/var/docs".into(),
                kind: FileKind::Directory,
                size: 0,
                modified_unix: Some(1762336800),
                permissions: None,
            },
            FileEntry {
                name: "report.pdf".into(),
                path: "/var/report.pdf".into(),
                kind: FileKind::File,
                size: 2048,
                modified_unix: Some(1762336800),
                permissions: None,
            },
        ]
    }

    #[test]
    fn test_build_native_row_models_and_row_mapping_with_parent() {
        let entries = sample_entries();
        let rows = build_native_row_models(&entries, true, ".. (上级目录)");
        assert_eq!(rows.len(), 3);
        assert!(rows[0].is_parent_row);
        assert_eq!(rows[1].name, "docs");
        assert_eq!(rows[2].extension, "pdf");

        assert_eq!(map_row_index_to_entry(0, true, &entries), Some(Err(())));
        assert_eq!(
            map_row_index_to_entry(1, true, &entries)
                .unwrap()
                .unwrap()
                .name,
            "docs"
        );
        assert_eq!(map_row_index_to_entry(99, true, &entries), None);
    }

    #[test]
    fn test_resolve_drop_destination_dir_prefers_hovered_directory() {
        let entries = sample_entries();
        assert_eq!(
            resolve_drop_destination_dir("/var", Some(&entries[0]), false),
            "/var/docs"
        );
        assert_eq!(
            resolve_drop_destination_dir("/var", Some(&entries[1]), false),
            "/var"
        );
        assert_eq!(resolve_drop_destination_dir("/var", None, false), "/var");
    }

    #[test]
    fn test_sanitize_external_drag_component_blocks_traversal_and_scrubs_illegal_chars() {
        assert_eq!(sanitize_external_drag_component(""), None);
        assert_eq!(sanitize_external_drag_component("   "), None);
        assert_eq!(sanitize_external_drag_component("."), None);
        assert_eq!(sanitize_external_drag_component(".."), None);
        assert_eq!(sanitize_external_drag_component("..."), None);
        assert_eq!(
            sanitize_external_drag_component("a/b\\c:d*e?.txt"),
            Some("a_b_c_d_e_.txt".into())
        );
        assert_eq!(
            sanitize_external_drag_component("bad\"<name>|here\x00\n.log"),
            Some("bad__name__here__.log".into())
        );
        assert_eq!(
            sanitize_external_drag_component("季度报告 2026.pdf"),
            Some("季度报告 2026.pdf".into())
        );
    }

    #[test]
    fn test_can_accept_pane_drop_enforces_cross_pane_and_root_rules() {
        use crate::models::ProtocolKind;

        let dir_entry = FileEntry {
            name: "docs".into(),
            path: "/var/docs".into(),
            kind: FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        };
        let file_entry = FileEntry {
            name: "report.pdf".into(),
            path: "/var/report.pdf".into(),
            kind: FileKind::File,
            size: 128,
            modified_unix: None,
            permissions: None,
        };
        let bucket_entry = FileEntry {
            name: "prod-bucket".into(),
            path: "/prod-bucket".into(),
            kind: FileKind::Bucket,
            size: 0,
            modified_unix: None,
            permissions: None,
        };

        // Explicit is_unwritable_pane_root checks: Windows local "/" vs macOS local "/",
        // S3 all-buckets root with Bucket entries vs S3 single-bucket root without Bucket entries.
        assert!(is_unwritable_pane_root(true, true, "/", None, &[]));
        assert!(!is_unwritable_pane_root(true, false, "/", None, &[]));
        assert!(!is_unwritable_pane_root(true, true, r"C:\", None, &[]));
        assert!(is_unwritable_pane_root(
            false,
            true,
            "/",
            Some(ProtocolKind::S3),
            std::slice::from_ref(&bucket_entry),
        ));
        assert!(!is_unwritable_pane_root(
            false,
            true,
            "/",
            Some(ProtocolKind::S3),
            &[dir_entry.clone(), file_entry.clone()],
        ));
        assert!(!is_unwritable_pane_root(
            false,
            true,
            "/",
            Some(ProtocolKind::Sftp),
            std::slice::from_ref(&dir_entry),
        ));

        // Same-pane drops are always rejected, even when hovering a folder
        assert!(!can_accept_pane_drop(
            true,
            Some(true),
            false,
            false,
            Some(&dir_entry)
        ));
        assert!(!can_accept_pane_drop(
            false,
            Some(false),
            false,
            false,
            Some(&dir_entry)
        ));

        // External files onto local pane are rejected
        assert!(!can_accept_pane_drop(true, None, true, false, None));
        assert!(!can_accept_pane_drop(
            true,
            None,
            true,
            false,
            Some(&dir_entry)
        ));

        // Remote onto local pane
        assert!(can_accept_pane_drop(true, Some(false), false, false, None));
        assert!(!can_accept_pane_drop(true, Some(false), false, true, None));
        assert!(!can_accept_pane_drop(
            true,
            Some(false),
            false,
            true,
            Some(&file_entry)
        ));
        assert!(can_accept_pane_drop(
            true,
            Some(false),
            false,
            true,
            Some(&dir_entry)
        ));

        // Local or external files onto remote pane
        assert!(can_accept_pane_drop(false, Some(true), false, false, None));
        assert!(can_accept_pane_drop(false, None, true, false, None));
        assert!(!can_accept_pane_drop(false, Some(true), false, true, None));
        assert!(!can_accept_pane_drop(
            false,
            None,
            true,
            true,
            Some(&file_entry)
        ));
        assert!(can_accept_pane_drop(
            false,
            Some(true),
            false,
            true,
            Some(&bucket_entry)
        ));
        assert!(can_accept_pane_drop(
            false,
            None,
            true,
            true,
            Some(&bucket_entry)
        ));
    }

    #[test]
    fn test_format_drop_target_label_extracts_leaf_or_root() {
        assert_eq!(
            format_drop_target_label(r"C:\Users\Admin\Downloads"),
            "Downloads"
        );
        assert_eq!(format_drop_target_label(r"C:\"), r"C:\");
        assert_eq!(
            format_drop_target_label("/prod-bucket/releases"),
            "releases"
        );
        assert_eq!(format_drop_target_label("/"), "/");
    }

    #[test]
    fn test_should_commit_inline_rename_ignores_empty_and_unchanged() {
        assert_eq!(should_commit_inline_rename("a.txt", "   "), None);
        assert_eq!(should_commit_inline_rename("a.txt", "a.txt"), None);
        assert_eq!(
            should_commit_inline_rename("a.txt", " b.txt "),
            Some("b.txt".to_string())
        );
    }

    #[test]
    fn test_compute_pane_visibility_hides_when_modal_or_disconnected() {
        assert!(compute_pane_visibility(true, false, 400, 300));
        assert!(!compute_pane_visibility(true, true, 400, 300));
        assert!(!compute_pane_visibility(false, false, 400, 300));
        assert!(!compute_pane_visibility(true, false, 0, 300));
    }

    #[test]
    fn test_compute_appkit_frame_converts_retina_pixels_and_flips_y() {
        let frame = compute_appkit_frame((20, 200, 800, 600), 2.0, 500.0, false);
        assert_eq!(frame, (10.0, 100.0, 400.0, 300.0));

        let flipped = compute_appkit_frame((20, 160, 800, 600), 2.0, 500.0, true);
        assert_eq!(flipped, (10.0, 80.0, 400.0, 300.0));
    }

    #[test]
    fn test_native_file_list_host_wakeup_fires_when_event_pushed() {
        let host = NativeFileListHost::new();
        let mut rx = host.subscribe_wakeup();
        assert!(rx.try_recv().is_err());

        host.push_event(NativePaneEvent::NavigateUp { is_local: true });
        assert_eq!(rx.try_recv().unwrap(), ());
        assert_eq!(
            host.drain_events(),
            vec![NativePaneEvent::NavigateUp { is_local: true }]
        );
    }

    #[test]
    fn test_resolve_inline_rename_entry_prefers_tracked_path_over_shifted_row() {
        let shifted_entries = vec![
            FileEntry {
                name: "00_new_folder".into(),
                path: "/var/00_new_folder".into(),
                kind: FileKind::Directory,
                size: 0,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "docs".into(),
                path: "/var/docs".into(),
                kind: FileKind::Directory,
                size: 0,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "report.pdf".into(),
                path: "/var/report.pdf".into(),
                kind: FileKind::File,
                size: 2048,
                modified_unix: None,
                permissions: None,
            },
        ];

        // Row 1 used to be "/var/docs", now "/var/00_new_folder" is at row 1 and "/var/docs" is at row 2.
        let resolved =
            resolve_inline_rename_entry(Some("/var/docs"), Some(1), true, &shifted_entries);
        assert_eq!(resolved.map(|e| e.path.as_str()), Some("/var/docs"));

        // If the tracked path was deleted mid-edit, abort rather than renaming whatever is now at row 1.
        let deleted =
            resolve_inline_rename_entry(Some("/var/deleted.txt"), Some(1), true, &shifted_entries);
        assert_eq!(deleted, None);

        // Without a tracked path hint, fall back to live row index mapping.
        let by_row = resolve_inline_rename_entry(None, Some(3), true, &shifted_entries);
        assert_eq!(by_row.map(|e| e.path.as_str()), Some("/var/report.pdf"));
    }

    #[test]
    fn test_macos_source_balances_retains_and_uses_weak_delegate_state() {
        let macos_src = include_str!("macos.rs");
        let delegate_block = macos_src
            .split("struct DelegateContext {")
            .nth(1)
            .and_then(|s| s.split('}').next())
            .expect("DelegateContext struct must exist in macos.rs");
        assert!(
            delegate_block.contains("state: Weak<Mutex<HostInner>>"),
            "DelegateContext must hold Weak<Mutex<HostInner>> to avoid Arc reference cycle"
        );
        assert!(
            !delegate_block.contains("Arc<Mutex<HostInner>>"),
            "DelegateContext must not hold strong Arc<Mutex<HostInner>>"
        );
        assert!(
            macos_src.contains("msg_send![tf, autorelease]"),
            "NSTextField subview must be autoreleased after addSubview"
        );
        assert!(
            macos_src.contains("msg_send![iv, autorelease]"),
            "NSImageView subview must be autoreleased after addSubview"
        );
        assert!(
            macos_src.contains("msg_send![item, autorelease]"),
            "NSMenuItem must be autoreleased after addItem"
        );
        assert!(
            macos_src.contains("rowForView:"),
            "macOS inline rename must resolve live row via [tableView rowForView:] instead of stale [tf tag]"
        );
        assert!(
            macos_src.contains("setSubmenu:"),
            "macOS Copy URL submenu must attach child NSMenu via setSubmenu:"
        );
        assert!(
            macos_src.contains("setAutoenablesItems:"),
            "macOS NSMenu must disable autoenablesItems so item setEnabled: is respected"
        );
        assert!(
            macos_src.contains("msg_send![submenu, autorelease]"),
            "macOS child submenu NSMenu must be autoreleased after setSubmenu:"
        );
        assert!(
            !macos_src.contains("msg_send![submenu, setDelegate:"),
            "macOS child submenu must not setDelegate: (would recursively trigger menuNeedsUpdate:)"
        );
        assert!(
            macos_src.contains("sel!(menuForEvent:)"),
            "RustduckFinderTableView must override menuForEvent: so right-clicking an unselected row selects it before menuNeedsUpdate:"
        );
        assert!(
            macos_src.contains("rowAtPoint:"),
            "table_menu_for_event must hit-test the right-clicked row via rowAtPoint:"
        );
        assert!(
            macos_src.contains("isRowSelected:"),
            "table_menu_for_event must check isRowSelected: so existing multi-selection is preserved"
        );
    }

    #[test]
    fn test_compute_pane_visibility_and_appkit_frame_reject_retina_infinity_overflow() {
        // f32::INFINITY as i32 saturates to i32::MAX on Rust; pane visibility must reject overflowed bounds
        assert!(
            !compute_pane_visibility(true, false, i32::MAX, 600),
            "overflowed i32::MAX width must never be treated as a valid visible pane"
        );
        assert!(
            !compute_pane_visibility(true, false, 800, i32::MAX),
            "overflowed i32::MAX height must never be treated as a valid visible pane"
        );

        // Even if huge pixel bounds reach compute_appkit_frame, dimensions must be clamped safely
        let (_x, _y, w, h) = compute_appkit_frame((0, 0, i32::MAX, i32::MAX), 2.0, 900.0, false);
        assert!(
            w <= 16_384.0 && h <= 900.0,
            "compute_appkit_frame must clamp overflowed dimensions instead of allocating a 1B-pt backing store, got ({w}, {h})"
        );
    }

    #[test]
    fn test_macos_avoids_nsuinteger_max_hang_and_metal_subview_conflict() {
        let macos_src = include_str!("macos.rs");
        assert!(
            !macos_src.contains("NSUInteger::MAX"),
            "NSIndexSet returns NSNotFound (isize::MAX as usize), never NSUInteger::MAX; comparing != NSUInteger::MAX hangs forever"
        );
        assert!(
            !macos_src.contains("msg_send![root_view, addSubview: sv]"),
            "NSScrollView must not be added directly inside CAMetalLayer-backed GPUIView"
        );
        assert!(
            macos_src.contains("makeViewWithIdentifier:"),
            "view_for_table_column must reuse NSTableCellView via makeViewWithIdentifier:owner:"
        );
        assert!(
            !macos_src.contains("iconForFile:"),
            "view_for_table_column must not call synchronous disk-hitting iconForFile: per row"
        );
        assert!(
            !macos_src.contains("arrayWithObjects:"),
            "macos.rs should use safe NSArray::from_retained_slice instead of raw arrayWithObjects: pointer arrays"
        );
        assert!(
            macos_src.contains("autoreleasepool"),
            "macos.rs must drain temporary Objective-C objects via autoreleasepool"
        );
        assert!(
            !macos_src.contains("static mut "),
            "macos.rs must avoid static mut for Rust edition 2024 compatibility"
        );

        let dual_pane_src = include_str!("../dual_pane_view.rs");
        assert!(
            !dual_pane_src.contains("resizable_panel().child("),
            "resizable_panel() defaults max_size to Pixels::MAX (f32::MAX), which overflows f32::MAX * 2.0 = INFINITY on Retina macOS"
        );
    }

    #[test]
    fn test_macos_modern_dragging_and_file_promise_invariants() {
        let macos_src = include_str!("macos.rs");

        assert!(
            !macos_src.contains("writeRowsWithIndexes:toPasteboard:"),
            "legacy cell-based drag source writeRowsWithIndexes:toPasteboard: must be removed"
        );
        assert!(
            macos_src.contains("sel!(tableView:pasteboardWriterForRow:)"),
            "RustduckTableDelegate must register modern tableView:pasteboardWriterForRow:"
        );
        assert!(
            macos_src.contains("sel!(tableView:draggingSession:willBeginAtPoint:forRowIndexes:)"),
            "RustduckTableDelegate must register tableView:draggingSession:willBeginAtPoint:forRowIndexes:"
        );
        assert!(
            macos_src.contains("sel!(tableView:draggingSession:endedAtPoint:operation:)"),
            "RustduckTableDelegate must register tableView:draggingSession:endedAtPoint:operation:"
        );
        assert!(
            macos_src.contains("NSFilePromiseProvider"),
            "macos.rs must vend NSFilePromiseProvider items for remote rows"
        );
        assert!(
            macos_src.contains("NSFilePromiseReceiver::readableDraggedTypes()"),
            "macos.rs must register NSFilePromiseReceiver::readableDraggedTypes() for cross-pane drags"
        );
        assert!(
            macos_src.contains("sel!(filePromiseProvider:fileNameForType:)"),
            "RustduckPromiseDelegate must implement filePromiseProvider:fileNameForType:"
        );
        assert!(
            macos_src.contains("sel!(filePromiseProvider:writePromiseToURL:completionHandler:)"),
            "RustduckPromiseDelegate must implement filePromiseProvider:writePromiseToURL:completionHandler:"
        );
        assert!(
            macos_src.contains("sel!(operationQueueForFilePromiseProvider:)"),
            "RustduckPromiseDelegate must implement operationQueueForFilePromiseProvider:"
        );
        assert!(
            macos_src.contains("setDropRow:"),
            "validate_drop must call setDropRow:dropOperation: for Finder-style folder highlighting"
        );
        assert!(
            macos_src.contains("draggingSource"),
            "validate_drop and accept_drop must inspect [info draggingSource]"
        );
        assert!(
            macos_src.contains("can_accept_pane_drop")
                && macos_src.contains("is_unwritable_pane_root")
                && macos_src.contains("sanitize_external_drag_component"),
            "macos.rs must reuse shared DnD policy and sanitization helpers"
        );

        let host_inner_block = macos_src
            .split("struct HostInner {")
            .nth(1)
            .and_then(|s| s.split('}').next())
            .expect("HostInner struct must exist in macos.rs");
        assert!(
            host_inner_block.contains("promise_delegate_obj: usize")
                && host_inner_block.contains("active_remote_drag_paths: Vec<String>")
                && host_inner_block.contains("active_session_promise_ids: Vec<String>"),
            "HostInner must retain promise_delegate_obj and track active drag paths/promise IDs"
        );

        let teardown_fn = macos_src
            .split("unsafe fn teardown_mac_controls(")
            .nth(1)
            .and_then(|s| s.split("impl Drop for HostInner").next())
            .expect("teardown_mac_controls must exist in macos.rs");
        assert!(
            teardown_fn.contains("promise_del") && teardown_fn.contains("release]"),
            "teardown_mac_controls must release retained RustduckPromiseDelegate"
        );

        let promise_dealloc_fn = macos_src
            .split("extern \"C\" fn promise_delegate_dealloc(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .expect("promise_delegate_dealloc must exist in macos.rs");
        assert!(
            promise_dealloc_fn.contains("Box::from_raw")
                && promise_dealloc_fn.contains("PromiseDelegateContext")
                && promise_dealloc_fn.contains("release]"),
            "promise_delegate_dealloc must free boxed PromiseDelegateContext and release its NSOperationQueue"
        );

        let extract_fn_body = |fn_sig: &str| -> &str {
            let start = macos_src
                .find(fn_sig)
                .unwrap_or_else(|| panic!("{fn_sig} must exist in macos.rs"));
            let after_sig = &macos_src[start..];
            let open_paren = after_sig
                .find('(')
                .unwrap_or_else(|| panic!("opening paren for {fn_sig} not found"));
            let mut paren_depth = 0usize;
            let mut close_paren = None;
            for (idx, ch) in after_sig[open_paren..].char_indices() {
                match ch {
                    '(' => paren_depth += 1,
                    ')' => {
                        paren_depth -= 1;
                        if paren_depth == 0 {
                            close_paren = Some(open_paren + idx);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let close_paren =
                close_paren.unwrap_or_else(|| panic!("closing paren for {fn_sig} not found"));
            let open_brace_offset = after_sig[close_paren..]
                .find('{')
                .map(|b| close_paren + b)
                .unwrap_or_else(|| panic!("opening brace for {fn_sig} not found"));
            let mut depth = 0usize;
            for (idx, ch) in after_sig[open_brace_offset..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return &after_sig[open_brace_offset..=open_brace_offset + idx];
                        }
                    }
                    _ => {}
                }
            }
            panic!("unclosed brace in {fn_sig}");
        };

        let assert_autorelease_return_outside_pool = |fn_sig: &str| {
            let body = extract_fn_body(fn_sig);
            assert!(
                body.contains("Retained::autorelease_return("),
                "{fn_sig} must return autoreleased object via Retained::autorelease_return"
            );
            let mut depth = 0isize;
            let mut pool_depths: Vec<isize> = Vec::new();
            let mut i = 0usize;
            while i < body.len() {
                let rest = &body[i..];
                if rest.starts_with("autoreleasepool(") {
                    pool_depths.push(depth);
                }
                if rest.starts_with("Retained::autorelease_return(") {
                    assert!(
                        pool_depths.is_empty(),
                        "{fn_sig} must never call Retained::autorelease_return inside a nested autoreleasepool"
                    );
                }
                let ch = rest.chars().next().unwrap();
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        while pool_depths.last().is_some_and(|&pd| depth <= pd) {
                            pool_depths.pop();
                        }
                    }
                    _ => {}
                }
                i += ch.len_utf8();
            }
        };

        assert_autorelease_return_outside_pool("extern \"C\" fn promise_delegate_file_name_for_type(");
        assert_autorelease_return_outside_pool("extern \"C\" fn promise_delegate_operation_queue(");
        assert_autorelease_return_outside_pool("extern \"C\" fn pasteboard_writer_for_row(");

        let will_begin_body = extract_fn_body("extern \"C\" fn dragging_session_will_begin(");
        let provider_block_tail = will_begin_body
            .split("let provider_block")
            .nth(1)
            .and_then(|s| s.split("dragging_item.setImageComponentsProvider").next())
            .expect("provider_block must exist in dragging_session_will_begin");
        assert!(
            provider_block_tail.contains("Retained::autorelease_return(")
                && !provider_block_tail.contains("autoreleasepool"),
            "provider_block must call Retained::autorelease_return without an inner autoreleasepool"
        );

        let view_for_col_body = extract_fn_body("extern \"C\" fn view_for_table_column(");
        assert!(
            !view_for_col_body.contains("autoreleasepool"),
            "view_for_table_column must not wrap its autoreleased cell return value in an inner autoreleasepool"
        );
    }

    #[test]
    fn test_collect_paths_from_index_set_terminates_on_ns_not_found_and_non_monotonic_index() {
        let entries = sample_entries();
        let rows = build_native_row_models(&entries, true, "..");

        // Empty NSIndexSet returns NSNotFound = isize::MAX as usize (NOT usize::MAX!)
        let empty = collect_paths_from_index_set(&rows, MACOS_NS_NOT_FOUND, |_| MACOS_NS_NOT_FOUND);
        assert!(empty.is_empty());

        // Selecting row 0 (parent "..") and row 2 ("/var/report.pdf") then NSNotFound
        let selected = collect_paths_from_index_set(&rows, 0, |cur| match cur {
            0 => 2,
            _ => MACOS_NS_NOT_FOUND,
        });
        assert_eq!(selected, vec!["/var/report.pdf".to_string()]);

        // Defensive guard: even a broken non-monotonic callback (returning same index) must terminate
        let non_monotonic = collect_paths_from_index_set(&rows, 1, |cur| cur);
        assert_eq!(non_monotonic, vec!["/var/docs".to_string()]);
    }

    #[test]
    fn test_sanitize_pane_bounds_px_clamps_to_viewport_and_rejects_non_finite() {
        // Retina 2x normal pane inside 1280x800 pt viewport
        assert_eq!(
            sanitize_pane_bounds_px(10.0, 80.0, 620.0, 650.0, 1280.0, 800.0, 2.0),
            Some((20, 160, 1240, 1300))
        );

        // Overflowed f32::INFINITY / f32::MAX width from unbounded Taffy layout is clamped to viewport (or rejected if non-finite)
        assert_eq!(
            sanitize_pane_bounds_px(0.0, 80.0, f32::INFINITY, 650.0, 1280.0, 800.0, 2.0),
            None
        );
        assert_eq!(
            sanitize_pane_bounds_px(0.0, 80.0, f32::NAN, 650.0, 1280.0, 800.0, 2.0),
            None
        );
        assert_eq!(
            sanitize_pane_bounds_px(640.0, 80.0, 50_000.0, 650.0, 1280.0, 800.0, 2.0),
            Some((1280, 160, 1280, 1300))
        );
        assert_eq!(
            sanitize_pane_bounds_px(0.0, 80.0, 0.0, 650.0, 1280.0, 800.0, 2.0),
            None
        );
    }

    #[test]
    fn test_native_file_list_host_teardown_closes_wakeup_stream_idempotently() {
        let host = NativeFileListHost::new();
        let mut rx = host.subscribe_wakeup();
        host.push_event(NativePaneEvent::NavigateUp { is_local: true });

        host.teardown();
        host.teardown();

        assert!(host.drain_events().is_empty());
        // After teardown drops wakeup senders, draining any buffered wakeup reaches Disconnected EOF
        while rx.try_recv().is_ok() {}
        assert!(
            matches!(
                rx.try_recv(),
                Err(futures::channel::mpsc::TryRecvError::Closed)
            ),
            "teardown must close wakeup channels so background watcher exits immediately"
        );
    }

    #[test]
    fn test_build_copy_url_menu_spec_covers_all_protocols_and_s3_presign_guards() {
        use crate::i18n::I18n;
        use crate::models::ProtocolKind;
        use crate::services::preferences::AppLanguage;
        use crate::storage::{
            RemoteUrlKind, S3_PRESIGN_1_HOUR, S3_PRESIGN_7_DAYS, S3_PRESIGN_15_MIN,
            S3_PRESIGN_24_HOURS,
        };

        let t = I18n::new(AppLanguage::EnUs);
        let dir_entry = FileEntry {
            name: "docs".into(),
            path: "/bucket/docs".into(),
            kind: FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        };
        let file_entry = FileEntry {
            name: "report.pdf".into(),
            path: "/bucket/report.pdf".into(),
            kind: FileKind::File,
            size: 2048,
            modified_unix: None,
            permissions: None,
        };
        let bucket_entry = FileEntry {
            name: "my-bucket".into(),
            path: "/my-bucket".into(),
            kind: FileKind::Bucket,
            size: 0,
            modified_unix: None,
            permissions: None,
        };
        let all_entries = vec![
            dir_entry.clone(),
            file_entry.clone(),
            bucket_entry.clone(),
        ];

        // resolve_selected_entries preserves selection order and ignores unknown paths
        let selected_paths = vec![
            "/bucket/report.pdf".to_string(),
            "/unknown/missing.txt".to_string(),
            "/bucket/docs".to_string(),
        ];
        let resolved = resolve_selected_entries(&selected_paths, &all_entries);
        assert_eq!(
            resolved.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["/bucket/report.pdf", "/bucket/docs"]
        );

        // Empty selection on S3: Submenu disabled and all actions disabled
        match build_copy_url_menu_spec(ProtocolKind::S3, &[], t) {
            CopyUrlMenuSpec::Submenu {
                label,
                enabled,
                items,
            } => {
                assert_eq!(label, t.ctx_copy_url());
                assert!(!enabled);
                assert_eq!(items.len(), 7);
                for item in &items {
                    if let CopyUrlMenuEntry::Action { enabled, .. } = item {
                        assert!(!enabled);
                    }
                }
            }
            other => panic!("expected Submenu for S3 empty selection, got {other:?}"),
        }

        // Single File on S3: 7 entries, all actions enabled
        match build_copy_url_menu_spec(ProtocolKind::S3, &[&file_entry], t) {
            CopyUrlMenuSpec::Submenu {
                label,
                enabled,
                items,
            } => {
                assert_eq!(label, t.ctx_copy_url());
                assert!(enabled);
                assert_eq!(
                    items,
                    vec![
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_s3_http_url().to_string(),
                            kind: RemoteUrlKind::S3Http,
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_s3_uri().to_string(),
                            kind: RemoteUrlKind::S3Uri,
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Separator,
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_s3_presigned(S3_PRESIGN_15_MIN),
                            kind: RemoteUrlKind::S3Presigned {
                                expires_secs: S3_PRESIGN_15_MIN,
                            },
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_s3_presigned(S3_PRESIGN_1_HOUR),
                            kind: RemoteUrlKind::S3Presigned {
                                expires_secs: S3_PRESIGN_1_HOUR,
                            },
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_s3_presigned(S3_PRESIGN_24_HOURS),
                            kind: RemoteUrlKind::S3Presigned {
                                expires_secs: S3_PRESIGN_24_HOURS,
                            },
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_s3_presigned(S3_PRESIGN_7_DAYS),
                            kind: RemoteUrlKind::S3Presigned {
                                expires_secs: S3_PRESIGN_7_DAYS,
                            },
                            enabled: true,
                        },
                    ]
                );
            }
            other => panic!("expected Submenu for S3 file selection, got {other:?}"),
        }

        // Directory, Bucket, and mixed [File, Directory] on S3:
        // Submenu enabled, S3Http & S3Uri enabled, all 4 presigned items disabled
        for selection in [
            vec![&dir_entry],
            vec![&bucket_entry],
            vec![&file_entry, &dir_entry],
        ] {
            match build_copy_url_menu_spec(ProtocolKind::S3, &selection, t) {
                CopyUrlMenuSpec::Submenu { enabled, items, .. } => {
                    assert!(enabled);
                    assert_eq!(items.len(), 7);
                    match &items[0] {
                        CopyUrlMenuEntry::Action { kind, enabled, .. } => {
                            assert_eq!(*kind, RemoteUrlKind::S3Http);
                            assert!(*enabled);
                        }
                        other => panic!("expected S3Http action, got {other:?}"),
                    }
                    match &items[1] {
                        CopyUrlMenuEntry::Action { kind, enabled, .. } => {
                            assert_eq!(*kind, RemoteUrlKind::S3Uri);
                            assert!(*enabled);
                        }
                        other => panic!("expected S3Uri action, got {other:?}"),
                    }
                    assert_eq!(items[2], CopyUrlMenuEntry::Separator);
                    for item in &items[3..] {
                        match item {
                            CopyUrlMenuEntry::Action {
                                kind: RemoteUrlKind::S3Presigned { .. },
                                enabled,
                                ..
                            } => assert!(!enabled),
                            other => panic!("expected disabled S3Presigned action, got {other:?}"),
                        }
                    }
                }
                other => panic!("expected Submenu for S3, got {other:?}"),
            }
        }

        // SFTP: Submenu with SftpScp and SftpUrl
        match build_copy_url_menu_spec(ProtocolKind::Sftp, &[&file_entry], t) {
            CopyUrlMenuSpec::Submenu {
                label,
                enabled,
                items,
            } => {
                assert_eq!(label, t.ctx_copy_url());
                assert!(enabled);
                assert_eq!(
                    items,
                    vec![
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_sftp_scp_path().to_string(),
                            kind: RemoteUrlKind::SftpScp,
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_sftp_url().to_string(),
                            kind: RemoteUrlKind::SftpUrl,
                            enabled: true,
                        },
                    ]
                );
            }
            other => panic!("expected Submenu for SFTP, got {other:?}"),
        }
        match build_copy_url_menu_spec(ProtocolKind::Sftp, &[], t) {
            CopyUrlMenuSpec::Submenu { enabled, items, .. } => {
                assert!(!enabled);
                assert!(items.iter().all(|i| matches!(
                    i,
                    CopyUrlMenuEntry::Action { enabled: false, .. }
                )));
            }
            other => panic!("expected Submenu for empty SFTP, got {other:?}"),
        }

        // SMB: Submenu with SmbUrl and SmbUnc
        match build_copy_url_menu_spec(ProtocolKind::Smb, &[&file_entry], t) {
            CopyUrlMenuSpec::Submenu {
                label,
                enabled,
                items,
            } => {
                assert_eq!(label, t.ctx_copy_url());
                assert!(enabled);
                assert_eq!(
                    items,
                    vec![
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_smb_url().to_string(),
                            kind: RemoteUrlKind::SmbUrl,
                            enabled: true,
                        },
                        CopyUrlMenuEntry::Action {
                            label: t.ctx_copy_smb_unc_path().to_string(),
                            kind: RemoteUrlKind::SmbUnc,
                            enabled: true,
                        },
                    ]
                );
            }
            other => panic!("expected Submenu for SMB, got {other:?}"),
        }
        match build_copy_url_menu_spec(ProtocolKind::Smb, &[], t) {
            CopyUrlMenuSpec::Submenu { enabled, items, .. } => {
                assert!(!enabled);
                assert!(items.iter().all(|i| matches!(
                    i,
                    CopyUrlMenuEntry::Action { enabled: false, .. }
                )));
            }
            other => panic!("expected Submenu for empty SMB, got {other:?}"),
        }

        // Single-item protocols: FTP, WebDAV, GoogleDrive, OneDrive
        for proto in [
            ProtocolKind::Ftp,
            ProtocolKind::WebDav,
            ProtocolKind::GoogleDrive,
            ProtocolKind::OneDrive,
        ] {
            assert_eq!(
                build_copy_url_menu_spec(proto, &[&file_entry], t),
                CopyUrlMenuSpec::Single {
                    label: t.ctx_copy_url().to_string(),
                    kind: RemoteUrlKind::Default,
                    enabled: true,
                }
            );
            assert_eq!(
                build_copy_url_menu_spec(proto, &[], t),
                CopyUrlMenuSpec::Single {
                    label: t.ctx_copy_url().to_string(),
                    kind: RemoteUrlKind::Default,
                    enabled: false,
                }
            );
        }

        // Tag codecs roundtrip all 11 supported menu RemoteUrlKind values (100..=110)
        let supported_kinds = [
            RemoteUrlKind::Default,
            RemoteUrlKind::S3Http,
            RemoteUrlKind::S3Uri,
            RemoteUrlKind::S3Presigned {
                expires_secs: S3_PRESIGN_15_MIN,
            },
            RemoteUrlKind::S3Presigned {
                expires_secs: S3_PRESIGN_1_HOUR,
            },
            RemoteUrlKind::S3Presigned {
                expires_secs: S3_PRESIGN_24_HOURS,
            },
            RemoteUrlKind::S3Presigned {
                expires_secs: S3_PRESIGN_7_DAYS,
            },
            RemoteUrlKind::SftpScp,
            RemoteUrlKind::SftpUrl,
            RemoteUrlKind::SmbUrl,
            RemoteUrlKind::SmbUnc,
        ];
        let mut tags = Vec::new();
        for kind in supported_kinds {
            let tag = remote_url_kind_to_menu_tag(kind);
            assert!((100..=110).contains(&tag), "unexpected tag {tag} for {kind:?}");
            assert_eq!(menu_tag_to_remote_url_kind(tag), Some(kind));
            tags.push(tag);
        }
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(tags, (100..=110).collect::<Vec<isize>>());

        // Out-of-range tags return None
        for bad_tag in [-1, 0, 1, 99, 111, isize::MAX] {
            assert_eq!(menu_tag_to_remote_url_kind(bad_tag), None);
        }
    }
}
