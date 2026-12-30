use crate::i18n::{I18n, current_language, i18n, set_current_language};
use crate::models::{
    Bookmark, ConnectionProxyMode, FileEntry, FileKind, FtpConfig, GoogleDriveConfig,
    OneDriveConfig, ProtocolConfig, ProtocolKind, S3AddressingStyle, S3Config, S3Preset,
    SftpConfig, SmbConfig, TransferDirection, TransferStatus, TransferTask, WebDavConfig,
    normalize_remote_path,
};
use crate::services::bookmark_store::{BookmarkStore, KeyringCredentialVault};
use crate::services::preferences::{
    AppLanguage, GlobalProxyMode, LocalStartupDirMode, PreferencesStore, S3UploadAcl,
    ThemePreference,
};
use crate::services::runtime::tokio_runtime;
use crate::services::transfer_manager::TransferManager;
use crate::services::update_checker::{
    DownloadCompletionAction, GITHUB_RELEASES_PAGE_URL, PreparedUpdate, UpdateCheckState,
    UpdateFailureKind, UpdateInstallState, UpdatePrepareOutcome, check_signed_manifest,
    cleanup_after_previous_update, count_active_transfers, discard_prepared_update,
    discard_staged_update, download_and_prepare_update, is_current_download_generation,
    progress_percent, resolve_download_completion_action, skip_update_version, take_for_apply,
};
use crate::storage::gdrive::{
    authorize_google_drive_in_browser, has_default_gdrive_oauth_credentials,
    validate_gdrive_oauth_config,
};
use crate::storage::local::LocalFileSystem;
use crate::storage::onedrive::{
    authorize_onedrive_in_browser, has_default_onedrive_oauth_credentials,
    validate_onedrive_oauth_config,
};
use crate::storage::{
    DeleteProgressCallback, RemoteUrlKind, StorageBackend, create_backend, is_operation_cancelled,
};
use crate::ui::action_modal::render_pane_action_modal;
use crate::ui::dual_pane_view::render_dual_pane_view;
use crate::ui::file_pane::{
    PaneInlineAction, SortColumn, filter_and_sort_entries, join_local_or_remote,
    parent_local_or_remote, resolve_rename_target_path, summarize_pane_entries,
};
use crate::ui::native_file_list::{
    NativeContextMenuAction, NativeFileListHost, NativePaneEvent, NativeRowViewModel,
    build_native_row_models,
};
use crate::ui::new_tab_view::render_new_tab_view;
use crate::ui::settings_modal::{APP_VERSION, SettingsTab, render_settings_modal};
use crate::ui::transfer_drawer::render_transfer_drawer;
use crate::ui::update_modal::{
    ModalCloseAction, UpdateDownloadSpeedTracker, render_update_modal, resolve_modal_close_action,
};
use crate::ui::{
    accent_amber, accent_blue, accent_green, accent_red, apply_theme_preference, bg_canvas,
    bg_elevated, border_subtle, protocol_icon_element, text_muted, text_primary, PROTOCOL_ICON_XS,
};
use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Sizable as _, TitleBar, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Entity, FocusHandle, IntoElement, MouseButton,
    PathPromptOptions, Render, Window, div, img, prelude::*, px,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingConnOp {
    Connect,
    Test,
    OAuth,
}

struct ActiveConnectAttempt {
    attempt_id: u64,
    op: PendingConnOp,
    cancel: CancellationToken,
    abort_handle: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
pub struct TabConnectAttemptTracker {
    next_attempt_id: u64,
    active: Option<ActiveConnectAttempt>,
}

impl TabConnectAttemptTracker {
    pub fn begin(&mut self, op: PendingConnOp) -> (u64, CancellationToken) {
        let _ = self.cancel_current();
        self.next_attempt_id = self.next_attempt_id.wrapping_add(1);
        if self.next_attempt_id == 0 {
            self.next_attempt_id = 1;
        }
        let attempt_id = self.next_attempt_id;
        let cancel = CancellationToken::new();
        self.active = Some(ActiveConnectAttempt {
            attempt_id,
            op,
            cancel: cancel.clone(),
            abort_handle: None,
        });
        (attempt_id, cancel)
    }

    pub fn attach_abort_handle(&mut self, attempt_id: u64, handle: tokio::task::AbortHandle) {
        match self.active.as_mut() {
            Some(active) if active.attempt_id == attempt_id => {
                active.abort_handle = Some(handle);
            }
            _ => {
                handle.abort();
            }
        }
    }

    pub fn cancel_current(&mut self) -> Option<PendingConnOp> {
        let active = self.active.take()?;
        active.cancel.cancel();
        if let Some(handle) = active.abort_handle {
            handle.abort();
        }
        Some(active.op)
    }

    pub fn finish_if_current(&mut self, attempt_id: u64) -> bool {
        if self.active.as_ref().map(|a| a.attempt_id) == Some(attempt_id) {
            self.active = None;
            true
        } else {
            false
        }
    }

    pub fn is_connecting(&self) -> bool {
        self.active.is_some()
    }

    pub fn pending_op(&self) -> Option<PendingConnOp> {
        self.active.as_ref().map(|a| a.op)
    }
}

impl Drop for TabConnectAttemptTracker {
    fn drop(&mut self) {
        let _ = self.cancel_current();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormFieldValues {
    pub bookmark_id: Option<Uuid>,
    pub protocol: ProtocolKind,
    pub name: String,
    pub secret: String,
    pub initial_path: String,
    pub sftp_host: String,
    pub sftp_port: String,
    pub sftp_user: String,
    pub sftp_key_path: String,
    pub ftp_host: String,
    pub ftp_port: String,
    pub ftp_user: String,
    pub ftp_use_tls: bool,
    pub s3_preset: S3Preset,
    pub s3_addressing: S3AddressingStyle,
    pub s3_endpoint: String,
    pub s3_region: String,
    pub s3_access_key: String,
    pub s3_bucket: String,
    pub smb_server: String,
    pub smb_port: String,
    pub smb_share: String,
    pub smb_user: String,
    pub smb_domain: String,
    pub webdav_endpoint: String,
    pub webdav_user: String,
    pub gdrive_client_id: String,
    pub gdrive_client_secret: String,
    pub onedrive_client_id: String,
    pub onedrive_client_secret: String,
    pub conn_proxy_mode: ConnectionProxyMode,
    pub conn_proxy_url: String,
}

impl FormFieldValues {
    pub fn blank_for_protocol(protocol: ProtocolKind) -> Self {
        Self {
            bookmark_id: None,
            protocol,
            name: String::new(),
            secret: String::new(),
            initial_path: "/".to_string(),
            sftp_host: String::new(),
            sftp_port: "22".to_string(),
            sftp_user: "root".to_string(),
            sftp_key_path: String::new(),
            ftp_host: String::new(),
            ftp_port: "21".to_string(),
            ftp_user: "anonymous".to_string(),
            ftp_use_tls: false,
            s3_preset: S3Preset::AlibabaOss,
            s3_addressing: S3AddressingStyle::VirtualHosted,
            s3_endpoint: "https://oss-cn-hangzhou.aliyuncs.com".to_string(),
            s3_region: "cn-hangzhou".to_string(),
            s3_access_key: String::new(),
            s3_bucket: String::new(),
            smb_server: String::new(),
            smb_port: "445".to_string(),
            smb_share: String::new(),
            smb_user: String::new(),
            smb_domain: String::new(),
            webdav_endpoint: String::new(),
            webdav_user: String::new(),
            gdrive_client_id: String::new(),
            gdrive_client_secret: String::new(),
            onedrive_client_id: String::new(),
            onedrive_client_secret: String::new(),
            conn_proxy_mode: ConnectionProxyMode::Default,
            conn_proxy_url: String::new(),
        }
    }

    pub fn from_bookmark(bm: &Bookmark, secret: &str) -> Self {
        let mut vals = Self::blank_for_protocol(bm.config.kind());
        vals.bookmark_id = Some(bm.id);
        vals.name = bm.name.clone();
        vals.secret = secret.to_string();

        match &bm.config {
            ProtocolConfig::Sftp(c) => {
                vals.sftp_host = c.host.clone();
                vals.sftp_port = c.port.to_string();
                vals.sftp_user = c.username.clone();
                vals.sftp_key_path = c.private_key_path.clone().unwrap_or_default();
                vals.initial_path = c.initial_path.clone();
                vals.conn_proxy_mode = c.proxy_mode.effective_mode(c.proxy_url.as_deref());
                vals.conn_proxy_url = c.proxy_url.clone().unwrap_or_default();
            }
            ProtocolConfig::Ftp(c) => {
                vals.ftp_host = c.host.clone();
                vals.ftp_port = c.port.to_string();
                vals.ftp_user = c.username.clone();
                vals.ftp_use_tls = c.use_tls;
                vals.initial_path = c.initial_path.clone();
                vals.conn_proxy_mode = c.proxy_mode.effective_mode(c.proxy_url.as_deref());
                vals.conn_proxy_url = c.proxy_url.clone().unwrap_or_default();
            }
            ProtocolConfig::S3(c) => {
                let effective_region =
                    crate::storage::s3::infer_s3_region_from_endpoint(&c.endpoint)
                        .unwrap_or_else(|| c.region.clone());
                vals.s3_preset = c.preset;
                vals.s3_addressing = c.addressing_style;
                vals.s3_endpoint = c.endpoint.clone();
                vals.s3_region = effective_region;
                vals.s3_access_key = c.access_key_id.clone();
                vals.s3_bucket = c.bucket.clone().unwrap_or_default();
                vals.initial_path = c.initial_prefix.clone();
                vals.conn_proxy_mode = c.proxy_mode.effective_mode(c.proxy_url.as_deref());
                vals.conn_proxy_url = c.proxy_url.clone().unwrap_or_default();
            }
            ProtocolConfig::Smb(c) => {
                vals.smb_server = c.server.clone();
                vals.smb_port = c.port.to_string();
                vals.smb_share = c.share.clone();
                vals.smb_user = c.username.clone();
                vals.smb_domain = c.domain.clone().unwrap_or_default();
                vals.initial_path = c.initial_path.clone();
            }
            ProtocolConfig::WebDav(c) => {
                vals.webdav_endpoint = c.endpoint.clone();
                vals.webdav_user = c.username.clone();
                vals.initial_path = c.initial_path.clone();
                vals.conn_proxy_mode = c.proxy_mode.effective_mode(c.proxy_url.as_deref());
                vals.conn_proxy_url = c.proxy_url.clone().unwrap_or_default();
            }
            ProtocolConfig::GoogleDrive(c) => {
                vals.gdrive_client_id = c.client_id.clone();
                vals.gdrive_client_secret = c.client_secret.clone().unwrap_or_default();
                vals.initial_path = c.initial_path.clone();
                vals.conn_proxy_mode = c.proxy_mode.effective_mode(c.proxy_url.as_deref());
                vals.conn_proxy_url = c.proxy_url.clone().unwrap_or_default();
            }
            ProtocolConfig::OneDrive(c) => {
                vals.onedrive_client_id = c.client_id.clone();
                vals.onedrive_client_secret = c.client_secret.clone().unwrap_or_default();
                vals.initial_path = c.initial_path.clone();
                vals.conn_proxy_mode = c.proxy_mode.effective_mode(c.proxy_url.as_deref());
                vals.conn_proxy_url = c.proxy_url.clone().unwrap_or_default();
            }
        }
        vals
    }

    fn normalized_proxy_pair(&self) -> (ConnectionProxyMode, Option<String>) {
        match self.conn_proxy_mode {
            ConnectionProxyMode::Default => (ConnectionProxyMode::Default, None),
            ConnectionProxyMode::Direct => (ConnectionProxyMode::Direct, None),
            ConnectionProxyMode::Custom => {
                let trimmed = self.conn_proxy_url.trim();
                if trimmed.is_empty() {
                    (ConnectionProxyMode::Default, None)
                } else {
                    (ConnectionProxyMode::Custom, Some(trimmed.to_string()))
                }
            }
        }
    }

    pub fn to_protocol_config(&self) -> ProtocolConfig {
        let initial_path = self.initial_path.trim().to_string();
        let (proxy_mode, proxy_url) = self.normalized_proxy_pair();
        match self.protocol {
            ProtocolKind::Sftp => ProtocolConfig::Sftp(SftpConfig {
                host: self.sftp_host.trim().to_string(),
                port: self.sftp_port.trim().parse::<u16>().unwrap_or(22),
                username: if self.sftp_user.trim().is_empty() {
                    "root".to_string()
                } else {
                    self.sftp_user.trim().to_string()
                },
                private_key_path: {
                    let k = self.sftp_key_path.trim();
                    if k.is_empty() {
                        None
                    } else {
                        Some(k.to_string())
                    }
                },
                initial_path,
                proxy_mode,
                proxy_url,
            }),
            ProtocolKind::Ftp => ProtocolConfig::Ftp(FtpConfig {
                host: self.ftp_host.trim().to_string(),
                port: self.ftp_port.trim().parse::<u16>().unwrap_or(21),
                username: if self.ftp_user.trim().is_empty() {
                    "anonymous".to_string()
                } else {
                    self.ftp_user.trim().to_string()
                },
                use_tls: self.ftp_use_tls,
                initial_path,
                proxy_mode,
                proxy_url,
            }),
            ProtocolKind::S3 => ProtocolConfig::S3(S3Config {
                preset: self.s3_preset,
                endpoint: self.s3_endpoint.trim().to_string(),
                region: self.s3_region.trim().to_string(),
                access_key_id: self.s3_access_key.trim().to_string(),
                bucket: {
                    let b = self.s3_bucket.trim();
                    if b.is_empty() {
                        None
                    } else {
                        Some(b.to_string())
                    }
                },
                initial_prefix: initial_path,
                addressing_style: self.s3_addressing,
                proxy_mode,
                proxy_url,
            }),
            ProtocolKind::Smb => ProtocolConfig::Smb(SmbConfig {
                server: self.smb_server.trim().to_string(),
                port: self.smb_port.trim().parse::<u16>().unwrap_or(445),
                share: self.smb_share.trim().to_string(),
                username: self.smb_user.trim().to_string(),
                domain: {
                    let d = self.smb_domain.trim();
                    if d.is_empty() {
                        None
                    } else {
                        Some(d.to_string())
                    }
                },
                initial_path,
            }),
            ProtocolKind::WebDav => ProtocolConfig::WebDav(WebDavConfig {
                endpoint: self.webdav_endpoint.trim().to_string(),
                username: self.webdav_user.trim().to_string(),
                initial_path,
                proxy_mode,
                proxy_url,
            }),
            ProtocolKind::GoogleDrive => ProtocolConfig::GoogleDrive(GoogleDriveConfig {
                client_id: self.gdrive_client_id.trim().to_string(),
                client_secret: {
                    let cs = self.gdrive_client_secret.trim();
                    if cs.is_empty() {
                        None
                    } else {
                        Some(cs.to_string())
                    }
                },
                proxy_mode,
                proxy_url,
                initial_path,
            }),
            ProtocolKind::OneDrive => ProtocolConfig::OneDrive(OneDriveConfig {
                client_id: self.onedrive_client_id.trim().to_string(),
                client_secret: {
                    let cs = self.onedrive_client_secret.trim();
                    if cs.is_empty() {
                        None
                    } else {
                        Some(cs.to_string())
                    }
                },
                proxy_mode,
                proxy_url,
                initial_path,
            }),
        }
    }
}

pub struct ConnectionFormInputs {
    pub bookmark_id: Option<Uuid>,
    pub protocol: ProtocolKind,
    pub s3_preset: S3Preset,
    pub s3_addressing: S3AddressingStyle,
    pub ftp_use_tls: bool,
    pub conn_proxy_mode: ConnectionProxyMode,
    pub bookmark_search_input: Entity<InputState>,
    pub name_input: Entity<InputState>,
    pub sftp_host_input: Entity<InputState>,
    pub sftp_port_input: Entity<InputState>,
    pub sftp_user_input: Entity<InputState>,
    pub sftp_key_path_input: Entity<InputState>,
    pub ftp_host_input: Entity<InputState>,
    pub ftp_port_input: Entity<InputState>,
    pub ftp_user_input: Entity<InputState>,
    pub s3_endpoint_input: Entity<InputState>,
    pub s3_region_input: Entity<InputState>,
    pub s3_access_key_input: Entity<InputState>,
    pub s3_bucket_input: Entity<InputState>,
    pub smb_server_input: Entity<InputState>,
    pub smb_port_input: Entity<InputState>,
    pub smb_share_input: Entity<InputState>,
    pub smb_user_input: Entity<InputState>,
    pub smb_domain_input: Entity<InputState>,
    pub webdav_endpoint_input: Entity<InputState>,
    pub webdav_user_input: Entity<InputState>,
    pub gdrive_client_id_input: Entity<InputState>,
    pub gdrive_client_secret_input: Entity<InputState>,
    pub onedrive_client_id_input: Entity<InputState>,
    pub onedrive_client_secret_input: Entity<InputState>,
    pub conn_proxy_input: Entity<InputState>,
    pub secret_input: Entity<InputState>,
    pub initial_path_input: Entity<InputState>,
}

impl ConnectionFormInputs {
    pub fn new(window: &mut Window, cx: &mut Context<RustduckWorkspace>) -> Self {
        let t = i18n();
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t.placeholder_search_bookmarks()));
        Self::new_with_search_and_protocol(search_input, ProtocolKind::S3, window, cx)
    }

    pub fn new_with_search_and_protocol(
        bookmark_search_input: Entity<InputState>,
        protocol: ProtocolKind,
        window: &mut Window,
        cx: &mut Context<RustduckWorkspace>,
    ) -> Self {
        let t = i18n();
        Self {
            bookmark_id: None,
            protocol,
            s3_preset: S3Preset::AlibabaOss,
            s3_addressing: S3AddressingStyle::VirtualHosted,
            ftp_use_tls: false,
            conn_proxy_mode: ConnectionProxyMode::Default,
            bookmark_search_input,
            name_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_conn_name())),
            sftp_host_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_sftp_host())),
            sftp_port_input: cx.new(|cx| InputState::new(window, cx).default_value("22")),
            sftp_user_input: cx.new(|cx| InputState::new(window, cx).default_value("root")),
            sftp_key_path_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_sftp_key_path())),
            ftp_host_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_ftp_host())),
            ftp_port_input: cx.new(|cx| InputState::new(window, cx).default_value("21")),
            ftp_user_input: cx.new(|cx| InputState::new(window, cx).default_value("anonymous")),
            s3_endpoint_input: cx.new(|cx| {
                InputState::new(window, cx).default_value("https://oss-cn-hangzhou.aliyuncs.com")
            }),
            s3_region_input: cx.new(|cx| InputState::new(window, cx).default_value("cn-hangzhou")),
            s3_access_key_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Access Key ID / SecretId")),
            s3_bucket_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_s3_bucket())),
            smb_server_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_smb_server())),
            smb_port_input: cx.new(|cx| InputState::new(window, cx).default_value("445")),
            smb_share_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_smb_share())),
            smb_user_input: cx.new(|cx| InputState::new(window, cx).placeholder("admin / guest")),
            smb_domain_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_smb_domain())),
            webdav_endpoint_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_webdav_endpoint())),
            webdav_user_input: cx.new(|cx| InputState::new(window, cx).placeholder("username")),
            gdrive_client_id_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(
                    t.placeholder_oauth_client_id_with_default(
                        has_default_gdrive_oauth_credentials(),
                    ),
                )
            }),
            gdrive_client_secret_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t.placeholder_gdrive_client_secret_with_default(
                        has_default_gdrive_oauth_credentials(),
                    ))
                    .masked(true)
            }),
            onedrive_client_id_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(
                    t.placeholder_oauth_client_id_with_default(
                        has_default_onedrive_oauth_credentials(),
                    ),
                )
            }),
            onedrive_client_secret_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t.placeholder_oauth_client_secret())
                    .masked(true)
            }),
            conn_proxy_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_conn_proxy_url())),
            secret_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t.placeholder_secret())
                    .masked(true)
            }),
            initial_path_input: cx.new(|cx| InputState::new(window, cx).default_value("/")),
        }
    }

    pub fn snapshot_values(&self, cx: &App) -> FormFieldValues {
        FormFieldValues {
            bookmark_id: self.bookmark_id,
            protocol: self.protocol,
            name: self.name_input.read(cx).value().to_string(),
            secret: self.secret_input.read(cx).value().to_string(),
            initial_path: self.initial_path_input.read(cx).value().to_string(),
            sftp_host: self.sftp_host_input.read(cx).value().to_string(),
            sftp_port: self.sftp_port_input.read(cx).value().to_string(),
            sftp_user: self.sftp_user_input.read(cx).value().to_string(),
            sftp_key_path: self.sftp_key_path_input.read(cx).value().to_string(),
            ftp_host: self.ftp_host_input.read(cx).value().to_string(),
            ftp_port: self.ftp_port_input.read(cx).value().to_string(),
            ftp_user: self.ftp_user_input.read(cx).value().to_string(),
            ftp_use_tls: self.ftp_use_tls,
            s3_preset: self.s3_preset,
            s3_addressing: self.s3_addressing,
            s3_endpoint: self.s3_endpoint_input.read(cx).value().to_string(),
            s3_region: self.s3_region_input.read(cx).value().to_string(),
            s3_access_key: self.s3_access_key_input.read(cx).value().to_string(),
            s3_bucket: self.s3_bucket_input.read(cx).value().to_string(),
            smb_server: self.smb_server_input.read(cx).value().to_string(),
            smb_port: self.smb_port_input.read(cx).value().to_string(),
            smb_share: self.smb_share_input.read(cx).value().to_string(),
            smb_user: self.smb_user_input.read(cx).value().to_string(),
            smb_domain: self.smb_domain_input.read(cx).value().to_string(),
            webdav_endpoint: self.webdav_endpoint_input.read(cx).value().to_string(),
            webdav_user: self.webdav_user_input.read(cx).value().to_string(),
            gdrive_client_id: self.gdrive_client_id_input.read(cx).value().to_string(),
            gdrive_client_secret: self.gdrive_client_secret_input.read(cx).value().to_string(),
            onedrive_client_id: self.onedrive_client_id_input.read(cx).value().to_string(),
            onedrive_client_secret: self
                .onedrive_client_secret_input
                .read(cx)
                .value()
                .to_string(),
            conn_proxy_mode: self.conn_proxy_mode,
            conn_proxy_url: self.conn_proxy_input.read(cx).value().to_string(),
        }
    }

    pub fn apply_values(
        &mut self,
        vals: &FormFieldValues,
        window: &mut Window,
        cx: &mut Context<RustduckWorkspace>,
    ) {
        self.bookmark_id = vals.bookmark_id;
        self.protocol = vals.protocol;
        self.s3_preset = vals.s3_preset;
        self.s3_addressing = vals.s3_addressing;
        self.ftp_use_tls = vals.ftp_use_tls;
        self.conn_proxy_mode = vals.conn_proxy_mode;

        self.name_input
            .update(cx, |s, cx| s.set_value(vals.name.clone(), window, cx));
        self.secret_input
            .update(cx, |s, cx| s.set_value(vals.secret.clone(), window, cx));
        self.initial_path_input.update(cx, |s, cx| {
            s.set_value(vals.initial_path.clone(), window, cx)
        });

        self.sftp_host_input
            .update(cx, |s, cx| s.set_value(vals.sftp_host.clone(), window, cx));
        self.sftp_port_input
            .update(cx, |s, cx| s.set_value(vals.sftp_port.clone(), window, cx));
        self.sftp_user_input
            .update(cx, |s, cx| s.set_value(vals.sftp_user.clone(), window, cx));
        self.sftp_key_path_input.update(cx, |s, cx| {
            s.set_value(vals.sftp_key_path.clone(), window, cx)
        });

        self.ftp_host_input
            .update(cx, |s, cx| s.set_value(vals.ftp_host.clone(), window, cx));
        self.ftp_port_input
            .update(cx, |s, cx| s.set_value(vals.ftp_port.clone(), window, cx));
        self.ftp_user_input
            .update(cx, |s, cx| s.set_value(vals.ftp_user.clone(), window, cx));

        self.s3_endpoint_input.update(cx, |s, cx| {
            s.set_value(vals.s3_endpoint.clone(), window, cx)
        });
        self.s3_region_input
            .update(cx, |s, cx| s.set_value(vals.s3_region.clone(), window, cx));
        self.s3_access_key_input.update(cx, |s, cx| {
            s.set_value(vals.s3_access_key.clone(), window, cx)
        });
        self.s3_bucket_input
            .update(cx, |s, cx| s.set_value(vals.s3_bucket.clone(), window, cx));

        self.smb_server_input
            .update(cx, |s, cx| s.set_value(vals.smb_server.clone(), window, cx));
        self.smb_port_input
            .update(cx, |s, cx| s.set_value(vals.smb_port.clone(), window, cx));
        self.smb_share_input
            .update(cx, |s, cx| s.set_value(vals.smb_share.clone(), window, cx));
        self.smb_user_input
            .update(cx, |s, cx| s.set_value(vals.smb_user.clone(), window, cx));
        self.smb_domain_input
            .update(cx, |s, cx| s.set_value(vals.smb_domain.clone(), window, cx));

        self.webdav_endpoint_input.update(cx, |s, cx| {
            s.set_value(vals.webdav_endpoint.clone(), window, cx)
        });
        self.webdav_user_input.update(cx, |s, cx| {
            s.set_value(vals.webdav_user.clone(), window, cx)
        });

        self.gdrive_client_id_input.update(cx, |s, cx| {
            s.set_value(vals.gdrive_client_id.clone(), window, cx)
        });
        self.gdrive_client_secret_input.update(cx, |s, cx| {
            s.set_value(vals.gdrive_client_secret.clone(), window, cx)
        });

        self.onedrive_client_id_input.update(cx, |s, cx| {
            s.set_value(vals.onedrive_client_id.clone(), window, cx)
        });
        self.onedrive_client_secret_input.update(cx, |s, cx| {
            s.set_value(vals.onedrive_client_secret.clone(), window, cx)
        });
        self.conn_proxy_input.update(cx, |s, cx| {
            s.set_value(vals.conn_proxy_url.clone(), window, cx)
        });
    }

    pub fn refresh_placeholders(&self, window: &mut Window, cx: &mut Context<RustduckWorkspace>) {
        let t = i18n();
        self.bookmark_search_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_search_bookmarks(), window, cx)
        });
        self.name_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_conn_name(), window, cx)
        });
        self.sftp_host_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_sftp_host(), window, cx)
        });
        self.sftp_key_path_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_sftp_key_path(), window, cx)
        });
        self.ftp_host_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_ftp_host(), window, cx)
        });
        self.s3_bucket_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_s3_bucket(), window, cx)
        });
        self.smb_server_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_smb_server(), window, cx)
        });
        self.smb_share_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_smb_share(), window, cx)
        });
        self.smb_domain_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_smb_domain(), window, cx)
        });
        self.webdav_endpoint_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_webdav_endpoint(), window, cx)
        });
        self.gdrive_client_id_input.update(cx, |s, cx| {
            s.set_placeholder(
                t.placeholder_oauth_client_id_with_default(has_default_gdrive_oauth_credentials()),
                window,
                cx,
            )
        });
        self.gdrive_client_secret_input.update(cx, |s, cx| {
            s.set_placeholder(
                t.placeholder_gdrive_client_secret_with_default(
                    has_default_gdrive_oauth_credentials(),
                ),
                window,
                cx,
            )
        });
        self.onedrive_client_id_input.update(cx, |s, cx| {
            s.set_placeholder(
                t.placeholder_oauth_client_id_with_default(
                    has_default_onedrive_oauth_credentials(),
                ),
                window,
                cx,
            )
        });
        self.onedrive_client_secret_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_oauth_client_secret(), window, cx)
        });
        self.conn_proxy_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_conn_proxy_url(), window, cx)
        });
        self.secret_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_secret(), window, cx)
        });
    }
}

#[derive(Debug, Clone)]
pub struct PaneVisibleCache {
    pub visible: Arc<Vec<FileEntry>>,
    pub rows: Arc<Vec<NativeRowViewModel>>,
    pub summary: (usize, usize, u64),
    pub revision: u64,
    initialized: bool,
    last_query: String,
    last_show_hidden: bool,
    last_sort_col: SortColumn,
    last_sort_ascending: bool,
    last_has_parent: bool,
    last_parent_label: String,
}

impl Default for PaneVisibleCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneVisibleCache {
    pub fn new() -> Self {
        Self {
            visible: Arc::new(Vec::new()),
            rows: Arc::new(Vec::new()),
            summary: (0, 0, 0),
            revision: 0,
            initialized: false,
            last_query: String::new(),
            last_show_hidden: false,
            last_sort_col: SortColumn::Name,
            last_sort_ascending: true,
            last_has_parent: false,
            last_parent_label: String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn force_rebuild(
        &mut self,
        raw_entries: &[FileEntry],
        query: &str,
        show_hidden: bool,
        sort_col: SortColumn,
        sort_ascending: bool,
        has_parent: bool,
        parent_label: &str,
    ) {
        let sorted =
            filter_and_sort_entries(raw_entries, query, show_hidden, sort_col, sort_ascending);
        let summary = summarize_pane_entries(&sorted);
        let rows = build_native_row_models(&sorted, has_parent, parent_label);

        self.visible = Arc::new(sorted);
        self.rows = Arc::new(rows);
        self.summary = summary;
        self.revision = self.revision.wrapping_add(1);
        self.initialized = true;
        self.last_query = query.to_string();
        self.last_show_hidden = show_hidden;
        self.last_sort_col = sort_col;
        self.last_sort_ascending = sort_ascending;
        self.last_has_parent = has_parent;
        self.last_parent_label = parent_label.to_string();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_if_needed(
        &mut self,
        raw_entries: &[FileEntry],
        query: &str,
        show_hidden: bool,
        sort_col: SortColumn,
        sort_ascending: bool,
        has_parent: bool,
        parent_label: &str,
    ) -> bool {
        if self.initialized
            && self.last_query == query
            && self.last_show_hidden == show_hidden
            && self.last_sort_col == sort_col
            && self.last_sort_ascending == sort_ascending
            && self.last_has_parent == has_parent
            && self.last_parent_label == parent_label
        {
            return false;
        }
        self.force_rebuild(
            raw_entries,
            query,
            show_hidden,
            sort_col,
            sort_ascending,
            has_parent,
            parent_label,
        );
        true
    }
}

pub fn sync_pane_selection(
    selected_paths: &mut Vec<String>,
    primary_path: &mut Option<String>,
    new_paths: Vec<String>,
) {
    let mut deduped = Vec::with_capacity(new_paths.len());
    let mut seen = HashSet::with_capacity(new_paths.len());
    for p in new_paths {
        if !p.is_empty() && seen.insert(p.clone()) {
            deduped.push(p);
        }
    }
    *primary_path = deduped.first().cloned();
    *selected_paths = deduped;
}

pub fn prune_selection_against_entries(
    selected_paths: &mut Vec<String>,
    primary_path: &mut Option<String>,
    entries: &[FileEntry],
) {
    let valid: HashSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    selected_paths.retain(|p| valid.contains(p.as_str()));
    *primary_path = selected_paths.first().cloned();
}

pub fn resolve_local_drop_sources(
    local_entries: &[FileEntry],
    source_paths: &[String],
) -> Vec<FileEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_path in source_paths {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        if let Some(existing) = local_entries.iter().find(|e| e.path == trimmed) {
            if !matches!(existing.kind, FileKind::Bucket) {
                out.push(existing.clone());
            }
            continue;
        }
        let path_obj = std::path::Path::new(trimmed);
        let Ok(meta) = std::fs::metadata(path_obj) else {
            continue;
        };
        let Some(name_os) = path_obj.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().to_string();
        if name.is_empty() {
            continue;
        }
        let kind = if meta.is_dir() {
            FileKind::Directory
        } else {
            FileKind::File
        };
        let size = if meta.is_dir() { 0 } else { meta.len() };
        out.push(FileEntry {
            name,
            path: trimmed.to_string(),
            kind,
            size,
            modified_unix: None,
            permissions: None,
        });
    }
    out
}

pub fn resolve_remote_drop_sources(
    remote_entries: &[FileEntry],
    source_paths: &[String],
) -> Vec<FileEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_path in source_paths {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        if let Some(existing) = remote_entries.iter().find(|e| e.path == trimmed) {
            if !matches!(existing.kind, FileKind::Bucket) {
                out.push(existing.clone());
            }
        }
    }
    out
}

pub fn resolve_reconnect_target_path(current_remote_path: &str, verified_root: &str) -> String {
    let trimmed = current_remote_path.trim();
    if trimmed.is_empty() {
        normalize_remote_path(verified_root)
    } else {
        normalize_remote_path(trimmed)
    }
}

pub async fn list_dir_with_reconnect_fallback(
    backend: &dyn StorageBackend,
    current_remote_path: &str,
    verified_root: &str,
) -> anyhow::Result<(String, Vec<FileEntry>)> {
    let preferred = resolve_reconnect_target_path(current_remote_path, verified_root);
    let root_norm = normalize_remote_path(verified_root);
    match backend.list_dir(&preferred).await {
        Ok(entries) => Ok((preferred, entries)),
        Err(primary_err) => {
            if preferred != root_norm
                && let Ok(root_entries) = backend.list_dir(&root_norm).await
            {
                return Ok((root_norm, root_entries));
            }
            if preferred != "/"
                && root_norm != "/"
                && let Ok(slash_entries) = backend.list_dir("/").await
            {
                return Ok(("/".to_string(), slash_entries));
            }
            Err(primary_err)
        }
    }
}

/// How long a directory listing may run before the pane shows loading
/// feedback. Fast listings finish inside this window and never flicker.
pub const PANE_LISTING_REVEAL_DELAY: std::time::Duration = std::time::Duration::from_millis(220);

/// An in-flight directory listing for one pane.
pub struct PaneListing {
    pub generation: u64,
    pub target_path: String,
    pub started_at: std::time::Instant,
    /// Set once the listing outlives [`PANE_LISTING_REVEAL_DELAY`].
    pub revealed: bool,
    abort_handle: tokio::task::AbortHandle,
}

impl PaneListing {
    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

impl Drop for PaneListing {
    fn drop(&mut self) {
        self.abort_handle.abort();
    }
}

/// UI refresh cadence for an active pane deletion once revealed.
pub const PANE_DELETE_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Sentinel value for [`PaneDeleteProgress::cancelled_snapshot`] before user cancellation.
pub const CANCELLED_SNAPSHOT_UNSET: u64 = u64::MAX;

/// Lock-free progress counters shared between a background deletion task and the UI pane.
pub struct PaneDeleteProgress {
    pub total_targets: usize,
    pub completed_targets: AtomicUsize,
    pub deleted_items: AtomicU64,
    /// Snapshot of `deleted_items` captured when the user explicitly cancels; [`CANCELLED_SNAPSHOT_UNSET`] otherwise.
    pub cancelled_snapshot: AtomicU64,
}

impl PaneDeleteProgress {
    pub fn new(total_targets: usize) -> Self {
        Self {
            total_targets,
            completed_targets: AtomicUsize::new(0),
            deleted_items: AtomicU64::new(0),
            cancelled_snapshot: AtomicU64::new(CANCELLED_SNAPSHOT_UNSET),
        }
    }
}

/// An in-flight single/batch deletion operation for one pane.
pub struct PaneDeleteOp {
    pub generation: u64,
    pub origin_path: String,
    pub dir_targets: Vec<String>,
    pub started_at: std::time::Instant,
    pub revealed: bool,
    pub progress: Arc<PaneDeleteProgress>,
    cancel: CancellationToken,
}

impl PaneDeleteOp {
    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

impl Drop for PaneDeleteOp {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneActivityKind {
    Listing,
    Deleting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneActivityView {
    pub kind: PaneActivityKind,
    pub label: String,
    pub cancel_tooltip: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostDeleteRefreshPlan {
    Skip,
    RefreshCurrent,
    RefreshCurrentWithFallback(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchDeleteOutcome {
    pub cancelled: bool,
    pub deleted_items: u64,
    pub failed_targets: usize,
    pub first_err: Option<String>,
}

pub fn format_pane_listing_label(elapsed_secs: u64, t: I18n) -> String {
    if elapsed_secs >= 1 {
        format!("{} {elapsed_secs}s", t.listing_in_progress())
    } else {
        t.listing_in_progress().to_string()
    }
}

pub fn format_pane_delete_label(
    total_targets: usize,
    completed_targets: usize,
    deleted_items: u64,
    elapsed_secs: u64,
    t: I18n,
) -> String {
    let base = if total_targets <= 1 {
        if deleted_items > 0 {
            format!(
                "{} {}",
                t.deleting_in_progress(),
                t.deleted_count_fragment(deleted_items)
            )
        } else {
            return if elapsed_secs >= 1 {
                format!("{} {elapsed_secs}s", t.deleting_in_progress())
            } else {
                t.deleting_in_progress().to_string()
            };
        }
    } else {
        let prefix = t.deleting_in_progress().trim_end_matches('…');
        let current = completed_targets.saturating_add(1).min(total_targets);
        if deleted_items > completed_targets as u64 {
            format!(
                "{prefix} ({current}/{total_targets} · {})",
                t.deleted_count_fragment(deleted_items)
            )
        } else {
            format!("{prefix} ({current}/{total_targets})")
        }
    };

    if elapsed_secs >= 1 {
        format!("{base} · {elapsed_secs}s")
    } else {
        base
    }
}

fn normalize_path_for_compare(path: &str, is_local: bool) -> String {
    if !is_local {
        return normalize_remote_path(path);
    }
    let replaced = path.trim().replace('\\', "/");
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_slash = false;
    for ch in replaced.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    #[cfg(windows)]
    let mut normalized = collapsed.to_lowercase();
    #[cfg(not(windows))]
    let mut normalized = collapsed;

    let is_windows_drive_root =
        cfg!(windows) && normalized.len() == 3 && normalized.ends_with(":/");
    if normalized.len() > 1 && !is_windows_drive_root {
        while normalized.len() > 1 && normalized.ends_with('/') {
            let still_drive_root =
                cfg!(windows) && normalized.len() == 3 && normalized.ends_with(":/");
            if still_drive_root {
                break;
            }
            normalized.pop();
        }
    }
    normalized
}

fn is_same_or_descendant_path(candidate: &str, ancestor: &str) -> bool {
    if candidate == ancestor {
        return true;
    }
    let ancestor_is_root =
        ancestor == "/" || (cfg!(windows) && ancestor.len() == 3 && ancestor.ends_with(":/"));
    if ancestor_is_root {
        return candidate.starts_with(ancestor);
    }
    candidate.starts_with(ancestor) && candidate.as_bytes().get(ancestor.len()) == Some(&b'/')
}

pub fn resolve_post_delete_refresh_plan(
    current_path: &str,
    origin_path: &str,
    dir_targets: &[String],
    is_local: bool,
) -> PostDeleteRefreshPlan {
    let norm_cur = normalize_path_for_compare(current_path, is_local);
    let norm_origin = normalize_path_for_compare(origin_path, is_local);
    if norm_cur == norm_origin {
        return PostDeleteRefreshPlan::RefreshCurrent;
    }
    for dir in dir_targets {
        let norm_dir = normalize_path_for_compare(dir, is_local);
        if is_same_or_descendant_path(&norm_cur, &norm_dir) {
            return PostDeleteRefreshPlan::RefreshCurrentWithFallback(origin_path.to_string());
        }
    }
    PostDeleteRefreshPlan::Skip
}

pub fn should_reconcile_trailing_cancelled_delete(
    cancelled_snapshot: u64,
    final_deleted: u64,
) -> bool {
    cancelled_snapshot != CANCELLED_SNAPSHOT_UNSET && final_deleted > cancelled_snapshot
}

pub fn is_same_remote_backend(
    current: Option<&Arc<dyn StorageBackend>>,
    origin: Option<&std::sync::Weak<dyn StorageBackend>>,
) -> bool {
    let Some(origin_weak) = origin else {
        return true;
    };
    current.is_some_and(|cur| {
        origin_weak
            .upgrade()
            .is_some_and(|orig| Arc::ptr_eq(cur, &orig))
    })
}

pub async fn execute_batch_delete_targets(
    backend: Arc<dyn StorageBackend>,
    targets: Vec<(String, bool)>,
    progress: Arc<PaneDeleteProgress>,
    cancel: CancellationToken,
) -> BatchDeleteOutcome {
    let mut cancelled = false;
    let mut failed_targets = 0usize;
    let mut first_err: Option<String> = None;

    let progress_cb_counter = Arc::clone(&progress);
    let on_deleted: DeleteProgressCallback = Arc::new(move |delta| {
        progress_cb_counter
            .deleted_items
            .fetch_add(delta, Ordering::Relaxed);
    });

    for (target_path, is_dir) in targets {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        match backend
            .remove_with_progress(
                &target_path,
                is_dir,
                Arc::clone(&on_deleted),
                cancel.clone(),
            )
            .await
        {
            Ok(()) => {
                progress.completed_targets.fetch_add(1, Ordering::Relaxed);
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
            }
            Err(err) => {
                if is_operation_cancelled(&err) || cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                failed_targets += 1;
                progress.completed_targets.fetch_add(1, Ordering::Relaxed);
                if first_err.is_none() {
                    first_err = Some(format!("{err}"));
                }
            }
        }
    }

    BatchDeleteOutcome {
        cancelled,
        deleted_items: progress.deleted_items.load(Ordering::Relaxed),
        failed_targets,
        first_err,
    }
}

pub fn select_active_pane_activity(
    listing_elapsed_secs: Option<u64>,
    deleting: Option<(usize, usize, u64, u64)>,
    t: I18n,
) -> Option<PaneActivityView> {
    if let Some((total_targets, completed_targets, deleted_items, elapsed_secs)) = deleting {
        return Some(PaneActivityView {
            kind: PaneActivityKind::Deleting,
            label: format_pane_delete_label(
                total_targets,
                completed_targets,
                deleted_items,
                elapsed_secs,
                t,
            ),
            cancel_tooltip: t.cancel_delete_tooltip().to_string(),
        });
    }
    listing_elapsed_secs.map(|secs| PaneActivityView {
        kind: PaneActivityKind::Listing,
        label: format_pane_listing_label(secs, t),
        cancel_tooltip: t.cancel_listing_tooltip().to_string(),
    })
}

#[derive(Debug, Clone, Default)]
struct PaneListRefreshOptions {
    preserve_status: bool,
    fallback_origin_path: Option<String>,
}

pub struct TabSession {
    pub id: Uuid,
    pub title: String,
    pub is_connected: bool,
    pub connect_tracker: TabConnectAttemptTracker,
    pub status_message: Option<String>,
    pub remote_error_banner: Option<String>,
    pub is_reconnecting_remote: bool,
    pub form: ConnectionFormInputs,
    pub local_backend: Arc<dyn StorageBackend>,
    pub remote_backend: Option<Arc<dyn StorageBackend>>,
    pub connected_protocol: Option<ProtocolKind>,
    pub local_path: String,
    pub remote_path: String,
    pub local_entries: Vec<FileEntry>,
    pub remote_entries: Vec<FileEntry>,
    pub selected_local_path: Option<String>,
    pub selected_remote_path: Option<String>,
    pub selected_local_paths: Vec<String>,
    pub selected_remote_paths: Vec<String>,
    pub cached_local_visible: Arc<Vec<FileEntry>>,
    pub cached_remote_visible: Arc<Vec<FileEntry>>,
    pub cached_local_rows: Arc<Vec<NativeRowViewModel>>,
    pub cached_remote_rows: Arc<Vec<NativeRowViewModel>>,
    pub cached_local_summary: (usize, usize, u64),
    pub cached_remote_summary: (usize, usize, u64),
    pub local_entries_revision: u64,
    pub remote_entries_revision: u64,
    local_cache: PaneVisibleCache,
    remote_cache: PaneVisibleCache,
    pub local_path_editing: bool,
    pub remote_path_editing: bool,
    pub local_inline_action: Option<PaneInlineAction>,
    pub remote_inline_action: Option<PaneInlineAction>,
    pub local_path_input: Entity<InputState>,
    pub remote_path_input: Entity<InputState>,
    pub local_filter_input: Entity<InputState>,
    pub remote_filter_input: Entity<InputState>,
    pub local_action_input: Entity<InputState>,
    pub remote_action_input: Entity<InputState>,
    pub new_folder_input: Entity<InputState>,
    pub show_hidden: bool,
    pub sort_column: SortColumn,
    pub sort_ascending: bool,
    /// Path whose entries the pane currently displays. `local_path` /
    /// `remote_path` jump ahead to the navigation target immediately, so this
    /// is what a cancelled navigation falls back to.
    pub local_shown_path: String,
    pub remote_shown_path: String,
    pub local_listing: Option<PaneListing>,
    pub remote_listing: Option<PaneListing>,
    listing_generation: u64,
    pub local_delete: Option<PaneDeleteOp>,
    pub remote_delete: Option<PaneDeleteOp>,
    delete_generation: u64,
}

impl TabSession {
    pub fn listing(&self, is_local: bool) -> Option<&PaneListing> {
        if is_local {
            self.local_listing.as_ref()
        } else {
            self.remote_listing.as_ref()
        }
    }

    fn listing_slot(&mut self, is_local: bool) -> &mut Option<PaneListing> {
        if is_local {
            &mut self.local_listing
        } else {
            &mut self.remote_listing
        }
    }

    /// Returns true (and clears the slot) when `generation` is still the
    /// pane's current listing; false for stale or cancelled results.
    fn finish_listing(&mut self, is_local: bool, generation: u64) -> bool {
        let slot = self.listing_slot(is_local);
        if slot.as_ref().is_some_and(|l| l.generation == generation) {
            // Task already finished; dropping only aborts a completed handle.
            *slot = None;
            true
        } else {
            false
        }
    }

    pub fn delete_op(&self, is_local: bool) -> Option<&PaneDeleteOp> {
        if is_local {
            self.local_delete.as_ref()
        } else {
            self.remote_delete.as_ref()
        }
    }

    fn delete_slot(&mut self, is_local: bool) -> &mut Option<PaneDeleteOp> {
        if is_local {
            &mut self.local_delete
        } else {
            &mut self.remote_delete
        }
    }

    fn finish_delete(&mut self, is_local: bool, generation: u64) -> bool {
        let slot = self.delete_slot(is_local);
        if slot.as_ref().is_some_and(|d| d.generation == generation) {
            *slot = None;
            true
        } else {
            false
        }
    }

    pub fn active_pane_activity(&self, is_local: bool, t: I18n) -> Option<PaneActivityView> {
        let listing_secs = self
            .listing(is_local)
            .filter(|l| l.revealed)
            .map(|l| l.elapsed_secs());
        let deleting = self.delete_op(is_local).filter(|d| d.revealed).map(|d| {
            (
                d.progress.total_targets,
                d.progress.completed_targets.load(Ordering::Relaxed),
                d.progress.deleted_items.load(Ordering::Relaxed),
                d.elapsed_secs(),
            )
        });
        select_active_pane_activity(listing_secs, deleting, t)
    }

    pub fn has_cancellable_pending_op(&self, is_local: bool) -> bool {
        self.delete_op(is_local).is_some()
            || self.listing(is_local).is_some_and(|l| l.revealed)
    }

    pub fn is_connecting(&self) -> bool {
        self.connect_tracker.is_connecting()
    }

    pub fn pending_conn_op(&self) -> Option<PendingConnOp> {
        self.connect_tracker.pending_op()
    }

    pub fn new(window: &mut Window, cx: &mut Context<RustduckWorkspace>) -> Self {
        Self::new_with_initial_local_dir(LocalFileSystem::initial_local_dir(), window, cx)
    }

    pub fn new_with_initial_local_dir(
        initial_local: String,
        window: &mut Window,
        cx: &mut Context<RustduckWorkspace>,
    ) -> Self {
        let t = i18n();
        let local_fs = LocalFileSystem::new();

        let local_for_input = initial_local.clone();
        let local_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t.placeholder_filter_local()));
        let remote_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t.placeholder_filter_remote()));

        cx.observe(&local_filter_input, |ws, _input, cx| {
            for tab in &mut ws.tabs {
                tab.sync_visible_caches_if_needed(cx);
            }
            cx.notify();
        })
        .detach();
        cx.observe(&remote_filter_input, |ws, _input, cx| {
            for tab in &mut ws.tabs {
                tab.sync_visible_caches_if_needed(cx);
            }
            cx.notify();
        })
        .detach();

        let mut session = Self {
            id: Uuid::new_v4(),
            title: t.default_tab_title().to_string(),
            is_connected: false,
            connect_tracker: TabConnectAttemptTracker::default(),
            status_message: None,
            remote_error_banner: None,
            is_reconnecting_remote: false,
            form: ConnectionFormInputs::new(window, cx),
            local_backend: Arc::new(local_fs),
            remote_backend: None,
            connected_protocol: None,
            local_shown_path: initial_local.clone(),
            remote_shown_path: "/".to_string(),
            local_listing: None,
            remote_listing: None,
            listing_generation: 0,
            local_delete: None,
            remote_delete: None,
            delete_generation: 0,
            local_path: initial_local,
            remote_path: "/".to_string(),
            local_entries: Vec::new(),
            remote_entries: Vec::new(),
            selected_local_path: None,
            selected_remote_path: None,
            selected_local_paths: Vec::new(),
            selected_remote_paths: Vec::new(),
            cached_local_visible: Arc::new(Vec::new()),
            cached_remote_visible: Arc::new(Vec::new()),
            cached_local_rows: Arc::new(Vec::new()),
            cached_remote_rows: Arc::new(Vec::new()),
            cached_local_summary: (0, 0, 0),
            cached_remote_summary: (0, 0, 0),
            local_entries_revision: 0,
            remote_entries_revision: 0,
            local_cache: PaneVisibleCache::new(),
            remote_cache: PaneVisibleCache::new(),
            local_path_editing: false,
            remote_path_editing: false,
            local_inline_action: None,
            remote_inline_action: None,
            local_path_input: cx
                .new(|cx| InputState::new(window, cx).default_value(local_for_input)),
            remote_path_input: cx.new(|cx| InputState::new(window, cx).default_value("/")),
            local_filter_input,
            remote_filter_input,
            local_action_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_inline_name())),
            remote_action_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_inline_name())),
            new_folder_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(t.placeholder_inline_name())),
            show_hidden: false,
            sort_column: SortColumn::Name,
            sort_ascending: true,
        };
        session.rebuild_visible_cache(true, cx);
        session.rebuild_visible_cache(false, cx);
        session
    }

    pub fn rebuild_visible_cache(&mut self, is_local: bool, cx: &App) {
        let parent_label = i18n().parent_dir_row_text();
        if is_local {
            let query = self.local_filter_input.read(cx).value().to_string();
            let has_parent = parent_local_or_remote(&self.local_path, true).is_some();
            self.local_cache.force_rebuild(
                &self.local_entries,
                &query,
                self.show_hidden,
                self.sort_column,
                self.sort_ascending,
                has_parent,
                parent_label,
            );
            self.cached_local_visible = Arc::clone(&self.local_cache.visible);
            self.cached_local_rows = Arc::clone(&self.local_cache.rows);
            self.cached_local_summary = self.local_cache.summary;
            self.local_entries_revision = self.local_cache.revision;
        } else {
            let query = self.remote_filter_input.read(cx).value().to_string();
            let has_parent = parent_local_or_remote(&self.remote_path, false).is_some();
            self.remote_cache.force_rebuild(
                &self.remote_entries,
                &query,
                self.show_hidden,
                self.sort_column,
                self.sort_ascending,
                has_parent,
                parent_label,
            );
            self.cached_remote_visible = Arc::clone(&self.remote_cache.visible);
            self.cached_remote_rows = Arc::clone(&self.remote_cache.rows);
            self.cached_remote_summary = self.remote_cache.summary;
            self.remote_entries_revision = self.remote_cache.revision;
        }
    }

    pub fn sync_visible_caches_if_needed(&mut self, cx: &App) {
        let parent_label = i18n().parent_dir_row_text();
        let local_query = self.local_filter_input.read(cx).value().to_string();
        let local_has_parent = parent_local_or_remote(&self.local_path, true).is_some();
        if self.local_cache.sync_if_needed(
            &self.local_entries,
            &local_query,
            self.show_hidden,
            self.sort_column,
            self.sort_ascending,
            local_has_parent,
            parent_label,
        ) {
            self.cached_local_visible = Arc::clone(&self.local_cache.visible);
            self.cached_local_rows = Arc::clone(&self.local_cache.rows);
            self.cached_local_summary = self.local_cache.summary;
            self.local_entries_revision = self.local_cache.revision;
        }

        let remote_query = self.remote_filter_input.read(cx).value().to_string();
        let remote_has_parent = parent_local_or_remote(&self.remote_path, false).is_some();
        if self.remote_cache.sync_if_needed(
            &self.remote_entries,
            &remote_query,
            self.show_hidden,
            self.sort_column,
            self.sort_ascending,
            remote_has_parent,
            parent_label,
        ) {
            self.cached_remote_visible = Arc::clone(&self.remote_cache.visible);
            self.cached_remote_rows = Arc::clone(&self.remote_cache.rows);
            self.cached_remote_summary = self.remote_cache.summary;
            self.remote_entries_revision = self.remote_cache.revision;
        }
    }

    pub fn refresh_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<RustduckWorkspace>,
    ) {
        let t = i18n();
        if !self.is_connected && I18n::is_default_tab_title(&self.title) {
            self.title = t.default_tab_title().to_string();
        }
        self.form.refresh_placeholders(window, cx);
        self.local_filter_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_filter_local(), window, cx)
        });
        self.remote_filter_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_filter_remote(), window, cx)
        });
        self.local_action_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_inline_name(), window, cx)
        });
        self.remote_action_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_inline_name(), window, cx)
        });
        self.new_folder_input.update(cx, |s, cx| {
            s.set_placeholder(t.placeholder_inline_name(), window, cx)
        });
        self.rebuild_visible_cache(true, cx);
        self.rebuild_visible_cache(false, cx);
    }

    pub fn active_action_modal(&self) -> Option<(bool, PaneInlineAction)> {
        if let Some(act) = &self.local_inline_action {
            Some((true, act.clone()))
        } else {
            self.remote_inline_action
                .as_ref()
                .map(|act| (false, act.clone()))
        }
    }

    pub fn has_action_modal(&self) -> bool {
        self.local_inline_action.is_some() || self.remote_inline_action.is_some()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_protocol_config_from_values(
    protocol: ProtocolKind,
    sftp_host: &str,
    sftp_port: &str,
    sftp_user: &str,
    sftp_key_path: &str,
    s3_preset: S3Preset,
    s3_endpoint: &str,
    s3_region: &str,
    s3_access_key: &str,
    s3_bucket: &str,
    s3_addressing: S3AddressingStyle,
    smb_server: &str,
    smb_port: &str,
    smb_share: &str,
    smb_user: &str,
    smb_domain: &str,
    initial_path: &str,
) -> ProtocolConfig {
    let mut vals = FormFieldValues::blank_for_protocol(protocol);
    vals.sftp_host = sftp_host.to_string();
    vals.sftp_port = sftp_port.to_string();
    vals.sftp_user = sftp_user.to_string();
    vals.sftp_key_path = sftp_key_path.to_string();
    vals.s3_preset = s3_preset;
    vals.s3_endpoint = s3_endpoint.to_string();
    vals.s3_region = s3_region.to_string();
    vals.s3_access_key = s3_access_key.to_string();
    vals.s3_bucket = s3_bucket.to_string();
    vals.s3_addressing = s3_addressing;
    vals.smb_server = smb_server.to_string();
    vals.smb_port = smb_port.to_string();
    vals.smb_share = smb_share.to_string();
    vals.smb_user = smb_user.to_string();
    vals.smb_domain = smb_domain.to_string();
    vals.initial_path = initial_path.to_string();
    vals.to_protocol_config()
}

/// Inspects a transfer snapshot for active work and new terminal transitions so the
/// watcher can refresh pane listings on completion and repaint on failed/cancelled states.
pub fn detect_transfer_watcher_updates(
    seen_completed: &mut HashSet<Uuid>,
    seen_terminal: &mut HashSet<Uuid>,
    tasks: &[TransferTask],
) -> (bool, bool, bool, bool) {
    let mut has_active = false;
    let mut newly_completed_upload = false;
    let mut newly_completed_download = false;
    let mut newly_failed_or_cancelled = false;

    let mut current_completed = HashSet::new();
    let mut current_terminal = HashSet::new();

    for task in tasks {
        match task.status {
            TransferStatus::Queued | TransferStatus::InProgress => {
                has_active = true;
            }
            TransferStatus::Completed => {
                current_completed.insert(task.id);
                if seen_completed.insert(task.id) {
                    match task.direction {
                        TransferDirection::Upload => newly_completed_upload = true,
                        TransferDirection::Download => newly_completed_download = true,
                    }
                }
            }
            TransferStatus::Failed(_) | TransferStatus::Cancelled => {
                current_terminal.insert(task.id);
                if seen_terminal.insert(task.id) {
                    newly_failed_or_cancelled = true;
                }
            }
            TransferStatus::Paused => {}
        }
    }

    seen_completed.retain(|id| current_completed.contains(id));
    seen_terminal.retain(|id| current_terminal.contains(id));

    (
        has_active,
        newly_completed_upload,
        newly_completed_download,
        newly_failed_or_cancelled,
    )
}

pub fn detect_newly_completed_transfers(
    seen_completed: &mut HashSet<Uuid>,
    tasks: &[TransferTask],
) -> (bool, bool, bool) {
    let mut ignored_terminal = HashSet::new();
    let (has_active, newly_completed_upload, newly_completed_download, _) =
        detect_transfer_watcher_updates(seen_completed, &mut ignored_terminal, tasks);
    (has_active, newly_completed_upload, newly_completed_download)
}

pub fn workspace_window_options(
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
) -> gpui_kit::WindowOptions {
    let mut window_options = TitleBar::window_options();
    window_options.window_bounds = Some(gpui_kit::WindowBounds::Windowed(bounds));
    window_options.focus = true;
    window_options.show = true;
    // Ensure Windows taskbar and Alt+Tab display "Rustduck" while keeping custom borderless titlebar
    if let Some(titlebar) = window_options.titlebar.as_mut() {
        titlebar.title = Some("Rustduck".into());
    }
    window_options
}

gpui_kit::actions!(rustduck, [QuitApp, CheckForUpdates]);

/// Returns the application quit policy. Unlike GPUI's `QuitMode::Default` (which uses
/// `QuitMode::Explicit` on macOS and leaves a windowless Dock icon), Rustduck always
/// exits the process when the main/last window closes.
pub fn preferred_app_quit_mode() -> gpui_kit::QuitMode {
    gpui_kit::QuitMode::LastWindowClosed
}

/// Determines whether closing a window should immediately quit the application process.
pub fn should_quit_after_window_closed(is_main_window: bool, remaining_windows: usize) -> bool {
    is_main_window || remaining_windows == 0
}

pub fn macos_quit_keybinding() -> gpui_kit::KeyBinding {
    gpui_kit::KeyBinding::new("cmd-q", QuitApp, None)
}

pub fn build_macos_app_menus_for_language(lang: AppLanguage) -> Vec<gpui_kit::Menu> {
    let t = I18n::new(lang);
    vec![gpui_kit::Menu::new("Rustduck").items([
        gpui_kit::MenuItem::action(t.menu_check_for_updates(), CheckForUpdates),
        gpui_kit::MenuItem::separator(),
        gpui_kit::MenuItem::action("Quit Rustduck", QuitApp),
    ])]
}

pub fn build_macos_app_menus() -> Vec<gpui_kit::Menu> {
    build_macos_app_menus_for_language(current_language())
}

pub fn refresh_macos_app_menus(cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        cx.set_menus(build_macos_app_menus());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cx;
    }
}

pub fn register_workspace_menu_actions(
    workspace: gpui_kit::WeakEntity<RustduckWorkspace>,
    cx: &mut App,
) {
    cx.on_action(move |_: &CheckForUpdates, cx| {
        let _ = workspace.update(cx, |ws, cx| {
            ws.open_update_modal_and_check(cx);
        });
    });
}

pub fn configure_app_lifecycle(cx: &mut App) {
    cx.set_quit_mode(preferred_app_quit_mode());
    cx.on_action(|_: &QuitApp, cx| {
        cx.quit();
    });
    #[cfg(target_os = "macos")]
    {
        cx.bind_keys([macos_quit_keybinding()]);
    }
    refresh_macos_app_menus(cx);
}

pub fn register_main_window_close_quit(main_window: gpui_kit::AnyWindowHandle, cx: &mut App) {
    let main_window_id = main_window.window_id();
    cx.on_window_closed(move |cx, closed_id| {
        if should_quit_after_window_closed(closed_id == main_window_id, cx.windows().len()) {
            cx.quit();
        }
    })
    .detach();
}

pub fn ensure_valid_local_dir_or_fallback(path: &str) -> (String, bool) {
    let trimmed = path.trim();
    #[cfg(target_os = "windows")]
    if trimmed.is_empty() || trimmed == "/" || trimmed == "\\" {
        return (trimmed.to_string(), false);
    }
    if !trimmed.is_empty()
        && std::fs::metadata(trimmed)
            .map(|m| m.is_dir())
            .unwrap_or(false)
    {
        return (trimmed.to_string(), false);
    }
    (LocalFileSystem::initial_local_dir(), true)
}

/// Dispatch decision when a new manual or background update check is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheckDispatchAction {
    Ignore,
    KeepInFlight {
        clear_failed_install: bool,
        upgrade_open_modal: bool,
    },
    StartNew,
}

/// Resolves how [`RustduckWorkspace::trigger_update_check`] handles an incoming manual or
/// automatic check request given the current check and install state. A manual request always
/// supersedes an in-flight background auto-check, while deduplicating against an already
/// in-flight manual check.
pub fn resolve_update_check_dispatch(
    is_checking: bool,
    in_flight_is_manual: bool,
    install_is_busy: bool,
    install_is_failed: bool,
    requested_manual: bool,
) -> UpdateCheckDispatchAction {
    if install_is_busy {
        return UpdateCheckDispatchAction::Ignore;
    }
    if is_checking {
        if !requested_manual {
            return UpdateCheckDispatchAction::Ignore;
        }
        if in_flight_is_manual {
            return UpdateCheckDispatchAction::KeepInFlight {
                clear_failed_install: install_is_failed,
                upgrade_open_modal: true,
            };
        }
        return UpdateCheckDispatchAction::StartNew;
    }
    UpdateCheckDispatchAction::StartNew
}

pub struct RustduckWorkspace {
    pub tabs: Vec<TabSession>,
    pub active_tab: usize,
    pub bookmark_store: BookmarkStore,
    pub preferences_store: PreferencesStore,
    pub transfer_manager: TransferManager,
    pub native_file_list_host: Arc<NativeFileListHost>,
    pub drawer_expanded: bool,
    pub settings_open: bool,
    pub settings_tab: SettingsTab,
    pub settings_custom_local_dir_input: Entity<InputState>,
    pub settings_global_proxy_input: Entity<InputState>,
    pub update_state: UpdateCheckState,
    pub update_install: UpdateInstallState,
    pub update_modal_open: bool,
    pub update_modal_focus: FocusHandle,
    update_check_generation: u64,
    update_check_is_manual: bool,
    update_check_open_modal_on_available: bool,
    update_cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    update_download_generation: u64,
    pending_prepared_update: Option<PreparedUpdate>,
    pub seen_completed_transfers: HashSet<Uuid>,
    pub seen_terminal_transfers: HashSet<Uuid>,
    last_window_title: String,
}

impl RustduckWorkspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pref_path = PreferencesStore::default_config_path();
        let preferences_store = PreferencesStore::load_or_init(pref_path)
            .expect("Failed to initialize PreferencesStore");

        let initial_lang = preferences_store.preferences().language;
        let initial_theme = preferences_store.preferences().theme;
        let initial_custom_dir = preferences_store.preferences().custom_local_dir.clone();
        let initial_global_proxy_url = preferences_store.preferences().global_proxy_url.clone();
        let effective_initial_local = preferences_store.resolve_effective_local_dir();
        set_current_language(initial_lang);
        refresh_macos_app_menus(cx);
        apply_theme_preference(initial_theme, Some(window), cx);

        cx.observe_window_appearance(window, |this, window, cx| {
            let pref = this.preferences_store.preferences().theme;
            if pref == ThemePreference::System {
                apply_theme_preference(ThemePreference::System, Some(window), cx);
                cx.notify();
            }
        })
        .detach();

        let settings_custom_local_dir_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n().placeholder_custom_local_dir())
                .default_value(initial_custom_dir)
        });
        cx.observe(&settings_custom_local_dir_input, |ws, input, _cx| {
            let val = input.read(_cx).value().trim().to_string();
            let _ = ws.preferences_store.set_custom_local_dir(val);
        })
        .detach();

        let settings_global_proxy_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n().placeholder_global_proxy_url())
                .default_value(initial_global_proxy_url)
        });
        cx.observe(&settings_global_proxy_input, |ws, input, _cx| {
            let val = input.read(_cx).value().trim().to_string();
            let _ = ws.preferences_store.set_global_proxy_url(val);
        })
        .detach();

        let vault = Arc::new(KeyringCredentialVault::new());
        let config_path = BookmarkStore::default_config_path();
        let bookmark_store = BookmarkStore::load_or_default(config_path, vault)
            .expect("Failed to initialize BookmarkStore");
        let first_tab = TabSession::new_with_initial_local_dir(effective_initial_local, window, cx);
        let native_file_list_host = Arc::new(NativeFileListHost::new());

        let mut ws = Self {
            tabs: vec![first_tab],
            active_tab: 0,
            bookmark_store,
            preferences_store,
            transfer_manager: TransferManager::new(3),
            native_file_list_host,
            drawer_expanded: false,
            settings_open: false,
            settings_tab: SettingsTab::General,
            settings_custom_local_dir_input,
            settings_global_proxy_input,
            update_state: UpdateCheckState::Idle,
            update_install: UpdateInstallState::Idle,
            update_modal_open: false,
            update_modal_focus: cx.focus_handle(),
            update_check_generation: 0,
            update_check_is_manual: false,
            update_check_open_modal_on_available: false,
            update_cancel_tx: None,
            update_download_generation: 0,
            pending_prepared_update: None,
            seen_completed_transfers: HashSet::new(),
            seen_terminal_transfers: HashSet::new(),
            last_window_title: String::new(),
        };
        ws.refresh_local_pane(0, window, cx);
        ws.start_transfer_watcher(cx);
        ws.start_native_event_watcher(window, cx);
        ws.start_previous_update_cleanup(cx);
        ws.start_daily_update_checker(cx);
        cx.on_app_quit(|ws, _cx| {
            ws.release_all_resources();
            std::future::ready(())
        })
        .detach();
        ws
    }

    /// Deterministically cancels active/queued transfers, drops all open remote storage
    /// connections across tabs, and tears down native OS file list controls & event streams.
    /// Idempotent across `on_app_quit` and `Drop`.
    pub fn release_all_resources(&mut self) {
        if let Some(cancel_tx) = self.update_cancel_tx.take() {
            let _ = cancel_tx.send(true);
        }
        self.update_check_generation = self.update_check_generation.wrapping_add(1);
        self.update_download_generation = self.update_download_generation.wrapping_add(1);
        let _ = discard_staged_update(&mut self.pending_prepared_update);
        self.transfer_manager.shutdown();
        for tab in &mut self.tabs {
            let _ = tab.connect_tracker.cancel_current();
            tab.local_delete = None;
            tab.remote_delete = None;
            tab.local_listing = None;
            tab.remote_listing = None;
            tab.remote_backend = None;
            tab.connected_protocol = None;
            tab.is_connected = false;
        }
        self.native_file_list_host.teardown();
    }

    pub fn set_auto_check_updates(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let _ = self.preferences_store.set_auto_check_updates(enabled);
        cx.notify();
    }

    pub fn set_s3_default_acl(&mut self, acl: S3UploadAcl, cx: &mut Context<Self>) {
        let _ = self.preferences_store.set_s3_default_acl(acl);
        cx.notify();
    }

    pub fn set_local_startup_mode(&mut self, mode: LocalStartupDirMode, cx: &mut Context<Self>) {
        let _ = self.preferences_store.set_local_startup_mode(mode);
        cx.notify();
    }

    pub fn set_global_proxy_mode(
        &mut self,
        mode: GlobalProxyMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.preferences_store.set_global_proxy_mode(mode);
        if mode == GlobalProxyMode::Custom {
            self.settings_global_proxy_input.update(cx, |s, cx| {
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub fn browse_custom_local_dir_in_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(dir_path) = paths.into_iter().next() {
                    let dir_str = dir_path.to_string_lossy().to_string();
                    let _ = this.update_in(cx, |ws, window, cx| {
                        ws.settings_custom_local_dir_input.update(cx, |s, cx| {
                            s.set_value(dir_str.clone(), window, cx);
                        });
                        let _ = ws.preferences_store.set_custom_local_dir(dir_str.clone());
                        let _ = ws
                            .preferences_store
                            .set_local_startup_mode(LocalStartupDirMode::Custom);
                        let active_idx = ws.active_tab.min(ws.tabs.len().saturating_sub(1));
                        ws.jump_to_path(active_idx, true, dir_str, window, cx);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub fn open_url_in_browser(url: &str) {
        let _ = open::that_detached(url);
    }

    pub fn open_update_modal(&mut self, cx: &mut Context<Self>) {
        self.native_file_list_host.hide_all();
        self.settings_open = false;
        self.update_modal_open = true;
        cx.notify();
    }

    pub fn open_update_modal_and_check(&mut self, cx: &mut Context<Self>) {
        self.native_file_list_host.hide_all();
        self.settings_open = false;
        self.update_modal_open = true;
        cx.notify();
        if !self.update_install.is_busy() {
            self.trigger_update_check(true, true, cx);
        }
    }

    pub fn close_update_modal(&mut self, cx: &mut Context<Self>) {
        match resolve_modal_close_action(&self.update_install) {
            ModalCloseAction::Ignore => {}
            ModalCloseAction::HideOnly => {
                self.update_modal_open = false;
                cx.notify();
            }
            ModalCloseAction::CloseAndClearFailure => {
                self.update_install = UpdateInstallState::Idle;
                self.update_modal_open = false;
                cx.notify();
            }
            ModalCloseAction::Close => {
                self.update_modal_open = false;
                cx.notify();
            }
        }
    }

    pub fn return_from_update_failure_to_details(&mut self, cx: &mut Context<Self>) {
        if matches!(self.update_install, UpdateInstallState::Failed { .. }) {
            self.update_install = UpdateInstallState::Idle;
            cx.notify();
        }
    }

    pub fn skip_current_available_update(&mut self, cx: &mut Context<Self>) {
        if self.update_install.is_busy() {
            return;
        }
        let version = match &mut self.update_state {
            UpdateCheckState::UpdateAvailable { update, skipped } => {
                *skipped = true;
                update.version.clone()
            }
            _ => return,
        };
        self.update_modal_open = false;
        cx.notify();

        tokio_runtime().spawn_blocking(move || {
            if let Err(err) = skip_update_version(&version) {
                eprintln!(
                    "rustduck: failed to persist skipped update version v{version}: {err:#}"
                );
            }
        });
    }

    pub fn cancel_update_download(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.update_install, UpdateInstallState::Downloading { .. }) {
            return;
        }
        if let Some(cancel_tx) = self.update_cancel_tx.take() {
            let _ = cancel_tx.send(true);
        }
        self.update_download_generation = self.update_download_generation.wrapping_add(1);
        self.update_install = UpdateInstallState::Idle;
        cx.notify();
    }

    pub fn cancel_staged_update_install(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.update_install,
            UpdateInstallState::ReadyToInstall { .. }
        ) {
            return;
        }
        if let Some(prepared) = self.pending_prepared_update.take() {
            tokio_runtime().spawn_blocking(move || discard_prepared_update(prepared));
        }
        self.update_install = UpdateInstallState::Idle;
        cx.notify();
    }

    pub fn confirm_restart_to_apply_update(&mut self, cx: &mut Context<Self>) {
        let version = match &self.update_install {
            UpdateInstallState::ReadyToInstall { version, .. } => version.clone(),
            _ => return,
        };
        let release_url = match &self.update_state {
            UpdateCheckState::UpdateAvailable { update, .. } => Some(update.release_url.clone()),
            _ => Some(GITHUB_RELEASES_PAGE_URL.to_string()),
        };
        let Some(prepared) = take_for_apply(&mut self.pending_prepared_update) else {
            self.update_install = UpdateInstallState::Failed {
                message: i18n().update_error_staged_missing().to_string(),
                release_url,
                kind: UpdateFailureKind::DownloadOrApply,
            };
            cx.notify();
            return;
        };
        self.apply_prepared_update_and_quit(version, release_url, prepared, cx);
    }

    pub fn trigger_update_check(
        &mut self,
        manual: bool,
        open_modal_on_available: bool,
        cx: &mut Context<Self>,
    ) {
        let action = resolve_update_check_dispatch(
            matches!(self.update_state, UpdateCheckState::Checking),
            self.update_check_is_manual,
            self.update_install.is_busy(),
            matches!(self.update_install, UpdateInstallState::Failed { .. }),
            manual,
        );
        match action {
            UpdateCheckDispatchAction::Ignore => return,
            UpdateCheckDispatchAction::KeepInFlight {
                clear_failed_install,
                upgrade_open_modal,
            } => {
                if upgrade_open_modal {
                    self.update_check_open_modal_on_available |= open_modal_on_available;
                }
                if clear_failed_install {
                    self.update_install = UpdateInstallState::Idle;
                    cx.notify();
                }
                return;
            }
            UpdateCheckDispatchAction::StartNew => {}
        }

        self.update_check_generation = self.update_check_generation.wrapping_add(1);
        let generation = self.update_check_generation;
        self.update_check_is_manual = manual;
        self.update_check_open_modal_on_available = open_modal_on_available;
        if manual {
            self.update_install = UpdateInstallState::Idle;
        }
        let previous_available = match &self.update_state {
            UpdateCheckState::UpdateAvailable { update, skipped } => {
                Some((update.clone(), *skipped))
            }
            _ => None,
        };
        self.update_state = UpdateCheckState::Checking;
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        tokio_runtime().spawn(async move {
            let res = check_signed_manifest(APP_VERSION, manual).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    if ws.update_check_generation != generation || ws.update_install.is_busy() {
                        return;
                    }
                    let open_modal = ws.update_check_open_modal_on_available;
                    ws.update_check_is_manual = false;
                    ws.update_check_open_modal_on_available = false;
                    match result {
                        Ok(state) => {
                            let now_unix = chrono::Utc::now().timestamp();
                            let _ = ws.preferences_store.set_last_update_check_unix(now_unix);
                            let is_available =
                                matches!(state, UpdateCheckState::UpdateAvailable { .. });
                            ws.update_state = state;
                            if manual && open_modal && is_available {
                                ws.settings_open = false;
                                ws.update_modal_open = true;
                            }
                        }
                        Err(err) => {
                            if manual {
                                ws.update_state = UpdateCheckState::Failed(
                                    format_single_line_status(&format!("{err:#}")),
                                );
                            } else if let Some((prev, skipped)) = previous_available {
                                ws.update_state = UpdateCheckState::UpdateAvailable {
                                    update: prev,
                                    skipped,
                                };
                            } else {
                                ws.update_state = UpdateCheckState::Idle;
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Starts downloading and verifying the available update artifact in place, or opens the
    /// GitHub Release page when the current platform does not support in-place self-apply.
    pub fn start_update_install(&mut self, cx: &mut Context<Self>) {
        if self.update_install.is_busy() {
            return;
        }
        let UpdateCheckState::UpdateAvailable { update, .. } = &self.update_state else {
            return;
        };
        let update = update.clone();
        let artifact = match (&update.artifact, update.can_self_apply) {
            (Some(artifact), true) => artifact.clone(),
            _ => {
                Self::open_url_in_browser(&update.release_url);
                return;
            }
        };

        if let Some(stale) = self.pending_prepared_update.take() {
            tokio_runtime().spawn_blocking(move || discard_prepared_update(stale));
        }

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        self.update_cancel_tx = Some(cancel_tx);
        self.update_download_generation = self.update_download_generation.wrapping_add(1);
        let generation = self.update_download_generation;

        self.update_install = UpdateInstallState::Downloading {
            version: update.version.clone(),
            downloaded: 0,
            total: artifact.size,
            bytes_per_sec: 0,
        };
        cx.notify();

        let (progress_tx, mut progress_rx) =
            futures::channel::mpsc::unbounded::<(rustduck_updater::DownloadProgress, u64)>();
        let (result_tx, result_rx) = futures::channel::oneshot::channel();
        let version = update.version.clone();
        tokio_runtime().spawn(async move {
            let throttle_state = std::sync::Mutex::new((
                Option::<std::time::Instant>::None,
                UpdateDownloadSpeedTracker::new(),
            ));
            let outcome = download_and_prepare_update(
                APP_VERSION,
                &version,
                &artifact,
                cancel_rx,
                move |p| {
                    let now = std::time::Instant::now();
                    let Ok(mut guard) = throttle_state.lock() else {
                        return;
                    };
                    let (last_emit, tracker) = &mut *guard;
                    let is_done = p.total > 0 && p.downloaded >= p.total;
                    let elapsed_ok = last_emit
                        .map(|prev| {
                            now.saturating_duration_since(prev)
                                >= std::time::Duration::from_millis(200)
                        })
                        .unwrap_or(true);
                    if is_done || elapsed_ok {
                        let speed = tracker.record(p.downloaded, now);
                        *last_emit = Some(now);
                        let _ = progress_tx.unbounded_send((p, speed));
                    }
                },
            )
            .await;
            let _ = result_tx.send(outcome);
        });

        cx.spawn(async move |this, cx| {
            while let Some((progress, speed)) = progress_rx.next().await {
                let alive = this.update(cx, |ws, cx| {
                    if !is_current_download_generation(ws.update_download_generation, generation) {
                        return;
                    }
                    if let UpdateInstallState::Downloading {
                        downloaded,
                        total,
                        bytes_per_sec,
                        ..
                    } = &mut ws.update_install
                    {
                        *downloaded = progress.downloaded;
                        *total = progress.total;
                        *bytes_per_sec = speed;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        let release_url = update.release_url.clone();
        cx.spawn(async move |this, cx| {
            let outcome = result_rx.await.unwrap_or_else(|_| {
                UpdatePrepareOutcome::Failed(i18n().update_error_other("update task was dropped"))
            });
            let _ = this.update(cx, |ws, cx| {
                if !is_current_download_generation(ws.update_download_generation, generation) {
                    if let UpdatePrepareOutcome::Prepared(prepared) = outcome {
                        tokio_runtime().spawn_blocking(move || discard_prepared_update(prepared));
                    }
                    return;
                }
                ws.update_cancel_tx = None;
                ws.finish_update_install(update.version, release_url, outcome, cx);
            });
        })
        .detach();
    }

    fn apply_prepared_update_and_quit(
        &mut self,
        version: String,
        release_url: Option<String>,
        prepared: PreparedUpdate,
        cx: &mut Context<Self>,
    ) {
        self.update_install = UpdateInstallState::Installing { version };
        match rustduck_updater::spawn_apply_helper(
            &prepared.staged,
            &prepared.target_exe,
            &prepared.cache_root,
        ) {
            Ok(()) => {
                // The detached helper waits for this process to exit, swaps in the new
                // version and relaunches it. `pending_prepared_update` was already taken
                // before this call, so `release_all_resources` preserves the staging dir.
                cx.notify();
                cx.quit();
            }
            Err(err) => {
                tokio_runtime().spawn_blocking(move || discard_prepared_update(prepared));
                let msg = i18n().update_error_other(&format!("{err:#}"));
                eprintln!("rustduck: self-update apply spawn failed: {msg}");
                self.update_install = UpdateInstallState::Failed {
                    message: format_single_line_status(&msg),
                    release_url,
                    kind: UpdateFailureKind::DownloadOrApply,
                };
                cx.notify();
            }
        }
    }

    fn finish_update_install(
        &mut self,
        version: String,
        release_url: String,
        outcome: UpdatePrepareOutcome,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            UpdatePrepareOutcome::Prepared(prepared) => {
                let tasks = self.transfer_manager.snapshot();
                let active_transfers = count_active_transfers(&tasks);
                match resolve_download_completion_action(self.update_modal_open, active_transfers) {
                    DownloadCompletionAction::ApplyAndQuit => {
                        self.apply_prepared_update_and_quit(
                            version,
                            Some(release_url),
                            prepared,
                            cx,
                        );
                    }
                    DownloadCompletionAction::StageReadyToInstall { active_transfers } => {
                        if let Some(old) = self.pending_prepared_update.replace(prepared) {
                            tokio_runtime().spawn_blocking(move || discard_prepared_update(old));
                        }
                        self.update_install = UpdateInstallState::ReadyToInstall {
                            version,
                            active_transfers,
                        };
                        cx.notify();
                    }
                }
            }
            UpdatePrepareOutcome::Cancelled => {
                self.update_install = UpdateInstallState::Idle;
                cx.notify();
            }
            UpdatePrepareOutcome::Failed(msg) => {
                eprintln!("rustduck: self-update failed: {msg}");
                self.update_install = UpdateInstallState::Failed {
                    message: format_single_line_status(&msg),
                    release_url: Some(release_url),
                    kind: UpdateFailureKind::DownloadOrApply,
                };
                cx.notify();
            }
        }
    }

    /// Removes leftovers of a previous self-update off the UI thread and opens the update modal
    /// when a previous apply rolled back so the user sees why the update did not take effect.
    fn start_previous_update_cleanup(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = futures::channel::oneshot::channel();
        tokio_runtime().spawn_blocking(move || {
            let _ = tx.send(cleanup_after_previous_update());
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Some(msg)) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    if !ws.update_install.is_busy() {
                        ws.update_install = UpdateInstallState::Failed {
                            message: format_single_line_status(&msg),
                            release_url: Some(GITHUB_RELEASES_PAGE_URL.to_string()),
                            kind: UpdateFailureKind::PreviousRollback,
                        };
                        ws.settings_open = false;
                        ws.update_modal_open = true;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn start_daily_update_checker(&mut self, cx: &mut Context<Self>) {
        let now_unix = chrono::Utc::now().timestamp();
        if self.preferences_store.preferences().auto_check_updates
            && !self.update_install.is_busy()
            && self
                .preferences_store
                .should_run_daily_update_check(now_unix)
        {
            self.trigger_update_check(false, false, cx);
        }

        cx.spawn(async move |this, cx| {
            loop {
                let (tx, rx) = futures::channel::oneshot::channel();
                tokio_runtime().spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    let _ = tx.send(());
                });
                if rx.await.is_err() {
                    break;
                }

                let keep_going = this.update(cx, |ws, cx| {
                    let now_unix = chrono::Utc::now().timestamp();
                    if ws.preferences_store.preferences().auto_check_updates
                        && !ws.update_install.is_busy()
                        && ws.preferences_store.should_run_daily_update_check(now_unix)
                    {
                        ws.trigger_update_check(false, false, cx);
                    }
                });
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn start_native_event_watcher(&self, window: &Window, cx: &mut Context<Self>) {
        let mut wakeup_rx = self.native_file_list_host.subscribe_wakeup();
        cx.spawn_in(window, async move |this, cx| {
            while wakeup_rx.next().await.is_some() {
                let alive = this
                    .update_in(cx, |ws, window, cx| {
                        let events = ws.native_file_list_host.drain_events();
                        if !events.is_empty() {
                            let active_idx = ws.active_tab.min(ws.tabs.len().saturating_sub(1));
                            ws.handle_native_pane_events(active_idx, events, window, cx);
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn set_language(&mut self, lang: AppLanguage, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.preferences_store.set_language(lang);
        set_current_language(lang);
        refresh_macos_app_menus(cx);
        let custom_dir_placeholder = i18n().placeholder_custom_local_dir();
        self.settings_custom_local_dir_input.update(cx, |s, cx| {
            s.set_placeholder(custom_dir_placeholder, window, cx)
        });
        let global_proxy_placeholder = i18n().placeholder_global_proxy_url();
        self.settings_global_proxy_input.update(cx, |s, cx| {
            s.set_placeholder(global_proxy_placeholder, window, cx)
        });
        for tab in &mut self.tabs {
            tab.refresh_placeholders(window, cx);
        }
        cx.notify();
    }

    pub fn toggle_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_lang = self.preferences_store.preferences().language.toggle();
        self.set_language(next_lang, window, cx);
    }

    pub fn set_theme(
        &mut self,
        theme: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.preferences_store.set_theme(theme);
        apply_theme_preference(theme, Some(window), cx);
        cx.notify();
    }

    pub fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_theme = self.preferences_store.preferences().theme.cycle_next();
        self.set_theme(next_theme, window, cx);
    }

    fn start_transfer_watcher(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let (tx, rx) = futures::channel::oneshot::channel();
                tokio_runtime().spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    let _ = tx.send(());
                });
                if rx.await.is_err() {
                    break;
                }

                let keep_going = this.update(cx, |ws, cx| {
                    let snap = ws.transfer_manager.snapshot();
                    let (has_active, up_done, down_done, terminal_changed) =
                        detect_transfer_watcher_updates(
                            &mut ws.seen_completed_transfers,
                            &mut ws.seen_terminal_transfers,
                            &snap,
                        );
                    let active_idx = ws.active_tab.min(ws.tabs.len().saturating_sub(1));
                    if down_done {
                        ws.spawn_local_list(active_idx, cx);
                    }
                    if up_done {
                        ws.spawn_remote_list(active_idx, cx);
                    }
                    if has_active || up_done || down_done || terminal_changed {
                        cx.notify();
                    }
                });
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn add_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial_local = self.preferences_store.resolve_effective_local_dir();
        let tab = TabSession::new_with_initial_local_dir(initial_local, window, cx);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.refresh_local_pane(self.active_tab, window, cx);
        cx.notify();
    }

    pub fn close_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(idx) {
            let _ = tab.connect_tracker.cancel_current();
            tab.local_delete = None;
            tab.remote_delete = None;
            tab.local_listing = None;
            tab.remote_listing = None;
        }
        if self.tabs.len() <= 1 {
            let initial_local = self.preferences_store.resolve_effective_local_dir();
            self.tabs[0] = TabSession::new_with_initial_local_dir(initial_local, window, cx);
            self.active_tab = 0;
            self.native_file_list_host.hide_all();
            self.refresh_local_pane(0, window, cx);
        } else {
            self.tabs.remove(idx);
            if self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            }
            if !self.tabs[self.active_tab].is_connected {
                self.native_file_list_host.hide_all();
            }
        }
        cx.notify();
    }

    pub fn cancel_tab_connect_op(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let t = i18n();
        if let Some(tab) = self.tabs.get_mut(tab_idx)
            && let Some(op) = tab.connect_tracker.cancel_current()
        {
            tab.is_reconnecting_remote = false;
            tab.status_message = Some(match op {
                PendingConnOp::Connect => t.msg_conn_cancelled(),
                PendingConnOp::Test => t.msg_test_cancelled(),
                PendingConnOp::OAuth => t.msg_oauth_cancelled(),
            });
            cx.notify();
        }
    }

    pub fn reset_form_for_new_connection(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let t = i18n();
        let _ = self.tabs[tab_idx].connect_tracker.cancel_current();
        self.tabs[tab_idx].remote_delete = None;
        let protocol = self.tabs[tab_idx].form.protocol;
        let search_input = self.tabs[tab_idx].form.bookmark_search_input.clone();
        let blank = FormFieldValues::blank_for_protocol(protocol);
        self.tabs[tab_idx].form.apply_values(&blank, window, cx);
        let fresh_form =
            ConnectionFormInputs::new_with_search_and_protocol(search_input, protocol, window, cx);
        self.tabs[tab_idx].form = fresh_form;
        self.tabs[tab_idx].status_message = Some(t.msg_reset_blank_form());
        cx.notify();
    }

    pub fn apply_s3_preset(
        &mut self,
        tab_idx: usize,
        preset: S3Preset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[tab_idx];
        tab.form.s3_preset = preset;
        tab.form.s3_addressing = preset.default_addressing_style();
        let region = tab.form.s3_region_input.read(cx).value().to_string();
        let endpoint = preset.default_endpoint(&region);
        tab.form
            .s3_endpoint_input
            .update(cx, |s, cx| s.set_value(endpoint, window, cx));
        cx.notify();
    }

    pub fn read_form_config(
        &self,
        tab_idx: usize,
        cx: &Context<Self>,
    ) -> (String, ProtocolConfig, String) {
        let vals = self.tabs[tab_idx].form.snapshot_values(cx);
        let cfg = vals.to_protocol_config();
        let display_name = if vals.name.trim().is_empty() {
            cfg.summary()
        } else {
            vals.name.trim().to_string()
        };

        (display_name, cfg, vals.secret)
    }

    pub fn save_current_form_as_bookmark(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let t = i18n();
        let (name, config, secret) = self.read_form_config(tab_idx, cx);
        let id = self.tabs[tab_idx]
            .form
            .bookmark_id
            .unwrap_or_else(Uuid::new_v4);
        self.tabs[tab_idx].form.bookmark_id = Some(id);
        let bm = Bookmark { id, name, config };
        match self.bookmark_store.upsert(bm, Some(&secret)) {
            Ok(()) => {
                self.tabs[tab_idx].status_message = Some(t.msg_saved_bookmark());
            }
            Err(e) => {
                self.tabs[tab_idx].status_message = Some(t.msg_save_bookmark_failed(&e));
            }
        }
        cx.notify();
    }

    pub fn export_bookmarks_dialog(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let default_dir = std::path::PathBuf::from(LocalFileSystem::initial_local_dir());
        let rx = cx.prompt_for_new_path(&default_dir, Some("rustduck-connections.json"));
        let tab_id = self.tabs[tab_idx].id;

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    let t = i18n();
                    let msg = match ws.bookmark_store.export_to_path(&path) {
                        Ok(count) => t.msg_exported_bookmarks(count, &path.to_string_lossy()),
                        Err(e) => t.msg_export_failed(&e),
                    };
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.status_message = Some(msg);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn import_bookmarks_dialog(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        let tab_id = self.tabs[tab_idx].id;

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |ws, cx| {
                        let t = i18n();
                        let msg = match ws.bookmark_store.import_from_path(&path) {
                            Ok(count) => t.msg_imported_bookmarks(count),
                            Err(e) => t.msg_import_failed(&e),
                        };
                        if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                            tab.status_message = Some(msg);
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub fn authorize_oauth_in_browser(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let t = i18n();
        let (_title, config, _secret) = self.read_form_config(tab_idx, cx);
        let provider = match config.kind() {
            ProtocolKind::GoogleDrive => "Google Drive",
            ProtocolKind::OneDrive => "OneDrive",
            other => other.short_tag(),
        };

        // Pre-flight validation BEFORE entering connecting state or opening system browser
        let preflight_err = match &config {
            ProtocolConfig::GoogleDrive(cfg) => validate_gdrive_oauth_config(cfg).err(),
            ProtocolConfig::OneDrive(cfg) => validate_onedrive_oauth_config(cfg).err(),
            _ => Some(anyhow::anyhow!(
                "OAuth browser login is only supported for Google Drive / OneDrive"
            )),
        };
        if let Some(err) = preflight_err {
            let _ = self.tabs[tab_idx].connect_tracker.cancel_current();
            self.tabs[tab_idx].status_message = Some(err.to_string());
            cx.notify();
            return;
        }

        let (attempt_id, cancel) = self.tabs[tab_idx]
            .connect_tracker
            .begin(PendingConnOp::OAuth);
        self.tabs[tab_idx].status_message = Some(t.msg_oauth_authorizing_browser(provider));
        cx.notify();

        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        let join_handle = tokio_runtime().spawn(async move {
            let res = match config {
                ProtocolConfig::GoogleDrive(cfg) => {
                    authorize_google_drive_in_browser(&cfg, cancel).await
                }
                ProtocolConfig::OneDrive(cfg) => authorize_onedrive_in_browser(&cfg, cancel).await,
                _ => Err(anyhow::anyhow!(
                    "OAuth browser login is only supported for Google Drive / OneDrive"
                )),
            };
            let _ = tx.send(res);
        });
        self.tabs[tab_idx]
            .connect_tracker
            .attach_abort_handle(attempt_id, join_handle.abort_handle());

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update_in(cx, |ws, window, cx| {
                    let t = i18n();
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tab.connect_tracker.finish_if_current(attempt_id) {
                            return;
                        }
                        match result {
                            Ok(refresh_token) => {
                                tab.form.secret_input.update(cx, |s, cx| {
                                    s.set_value(refresh_token.clone(), window, cx)
                                });
                                if let Some(bm_id) = tab.form.bookmark_id {
                                    let _ = ws.bookmark_store.set_secret(bm_id, &refresh_token);
                                }
                                tab.status_message = Some(t.msg_oauth_authorized_ok(provider));
                            }
                            Err(e) => {
                                tab.status_message =
                                    Some(t.msg_oauth_authorize_failed(provider, &e));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn load_bookmark_into_form(
        &mut self,
        tab_idx: usize,
        bm: &Bookmark,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let t = i18n();
        let _ = self.tabs[tab_idx].connect_tracker.cancel_current();
        self.tabs[tab_idx].remote_delete = None;
        let secret = self
            .bookmark_store
            .get_secret(bm.id)
            .ok()
            .flatten()
            .unwrap_or_default();
        let secret_missing = secret.trim().is_empty()
            && match &bm.config {
                ProtocolConfig::S3(_) | ProtocolConfig::WebDav(_) => true,
                ProtocolConfig::Sftp(c) => c
                    .private_key_path
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .is_empty(),
                ProtocolConfig::Ftp(c) => {
                    !c.username.trim().is_empty()
                        && !c.username.trim().eq_ignore_ascii_case("anonymous")
                }
                ProtocolConfig::Smb(_)
                | ProtocolConfig::GoogleDrive(_)
                | ProtocolConfig::OneDrive(_) => false,
            };
        let vals = FormFieldValues::from_bookmark(bm, &secret);
        let tab = &mut self.tabs[tab_idx];
        tab.form.apply_values(&vals, window, cx);
        tab.status_message = Some(if secret_missing {
            t.msg_loaded_bookmark_missing_secret(&bm.name)
        } else {
            t.msg_loaded_bookmark(&bm.name)
        });
        cx.notify();
    }

    pub fn test_connection_tab(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let t = i18n();
        let _ = self.tabs[tab_idx].connect_tracker.cancel_current();
        self.tabs[tab_idx].remote_delete = None;
        let (_title, config, secret) = self.read_form_config(tab_idx, cx);
        let backend = match create_backend(&config, &secret) {
            Ok(b) => b,
            Err(e) => {
                self.tabs[tab_idx].status_message = Some(t.msg_invalid_conn_params(&e));
                cx.notify();
                return;
            }
        };

        let (attempt_id, cancel) = self.tabs[tab_idx]
            .connect_tracker
            .begin(PendingConnOp::Test);
        self.tabs[tab_idx].status_message = Some(t.msg_testing_connection());
        cx.notify();

        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        let join_handle = tokio_runtime().spawn(async move {
            let res = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("Connection test cancelled")),
                r = backend.connect_and_verify() => r.map(|root| (root, backend.exported_secret())),
            };
            let _ = tx.send(res);
        });
        self.tabs[tab_idx]
            .connect_tracker
            .attach_abort_handle(attempt_id, join_handle.abort_handle());

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update_in(cx, |ws, window, cx| {
                    let t = i18n();
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tab.connect_tracker.finish_if_current(attempt_id) {
                            return;
                        }
                        match result {
                            Ok((root, maybe_secret)) => {
                                if let Some(new_sec) = maybe_secret {
                                    tab.form.secret_input.update(cx, |s, cx| {
                                        s.set_value(new_sec.clone(), window, cx)
                                    });
                                    if let Some(bm_id) = tab.form.bookmark_id {
                                        let _ = ws.bookmark_store.set_secret(bm_id, &new_sec);
                                    }
                                }
                                tab.status_message = Some(t.msg_test_conn_ok(&root));
                            }
                            Err(e) => {
                                tab.status_message = Some(t.msg_test_conn_failed(&e));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn connect_tab(&mut self, tab_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let t = i18n();
        let _ = self.tabs[tab_idx].connect_tracker.cancel_current();
        self.tabs[tab_idx].remote_delete = None;
        let (title, config, secret) = self.read_form_config(tab_idx, cx);
        let protocol_kind = config.kind();
        let backend = match create_backend(&config, &secret) {
            Ok(b) => b,
            Err(e) => {
                self.tabs[tab_idx].status_message = Some(t.msg_invalid_conn_params(&e));
                cx.notify();
                return;
            }
        };

        let (attempt_id, cancel) = self.tabs[tab_idx]
            .connect_tracker
            .begin(PendingConnOp::Connect);
        self.tabs[tab_idx].status_message = Some(t.msg_connecting_handshake());
        cx.notify();

        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        let join_handle = tokio_runtime().spawn(async move {
            let connect_fut = async {
                let initial_path = backend.connect_and_verify().await?;
                let entries = backend.list_dir(&initial_path).await?;
                Ok::<_, anyhow::Error>((backend, initial_path, entries))
            };
            let res = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("Connection cancelled")),
                r = connect_fut => r,
            };
            let _ = tx.send(res);
        });
        self.tabs[tab_idx]
            .connect_tracker
            .attach_abort_handle(attempt_id, join_handle.abort_handle());

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update_in(cx, |ws, window, cx| {
                    let t = i18n();
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tab.connect_tracker.finish_if_current(attempt_id) {
                            return;
                        }
                        match result {
                            Ok((backend, initial_path, entries)) => {
                                if let Some(new_sec) = backend.exported_secret() {
                                    tab.form.secret_input.update(cx, |s, cx| {
                                        s.set_value(new_sec.clone(), window, cx)
                                    });
                                    if let Some(bm_id) = tab.form.bookmark_id {
                                        let _ = ws.bookmark_store.set_secret(bm_id, &new_sec);
                                    }
                                }
                                tab.title = title;
                                tab.is_connected = true;
                                tab.connected_protocol = Some(protocol_kind);
                                tab.remote_backend = Some(backend);
                                tab.remote_listing = None;
                                tab.remote_delete = None;
                                tab.remote_shown_path = initial_path.clone();
                                tab.remote_path = initial_path;
                                tab.remote_entries = entries;
                                tab.remote_error_banner = None;
                                tab.is_reconnecting_remote = false;
                                sync_pane_selection(
                                    &mut tab.selected_remote_paths,
                                    &mut tab.selected_remote_path,
                                    Vec::new(),
                                );
                                tab.remote_inline_action = None;
                                tab.rebuild_visible_cache(false, cx);
                                tab.status_message = Some(t.msg_connected_ready());
                            }
                            Err(e) => {
                                tab.status_message = Some(t.msg_connect_failed(&e));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn reconnect_remote_session(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tab_idx >= self.tabs.len() || !self.tabs[tab_idx].is_connected {
            return;
        }
        let t = i18n();
        let _ = self.tabs[tab_idx].connect_tracker.cancel_current();
        self.tabs[tab_idx].remote_delete = None;
        let (_title, config, mut secret) = self.read_form_config(tab_idx, cx);
        let protocol_kind = config.kind();
        if let Some(live_sec) = self.tabs[tab_idx]
            .remote_backend
            .as_ref()
            .and_then(|b| b.exported_secret())
            .filter(|s| !s.trim().is_empty())
        {
            secret = live_sec;
        } else if secret.trim().is_empty()
            && let Some(bm_id) = self.tabs[tab_idx].form.bookmark_id
            && let Ok(Some(saved_sec)) = self.bookmark_store.get_secret(bm_id)
        {
            secret = saved_sec;
        }

        let backend = match create_backend(&config, &secret) {
            Ok(b) => b,
            Err(e) => {
                let clean = format_single_line_status(&format!("{e}"));
                self.tabs[tab_idx].is_reconnecting_remote = false;
                self.tabs[tab_idx].remote_error_banner = Some(clean.clone());
                self.tabs[tab_idx].status_message = Some(t.msg_remote_conn_lost(&clean));
                cx.notify();
                return;
            }
        };

        let current_remote_path = self.tabs[tab_idx].remote_path.clone();
        let (attempt_id, cancel) = self.tabs[tab_idx]
            .connect_tracker
            .begin(PendingConnOp::Connect);
        self.tabs[tab_idx].is_reconnecting_remote = true;
        self.tabs[tab_idx].status_message = Some(t.msg_reconnecting_remote());
        cx.notify();

        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        let join_handle = tokio_runtime().spawn(async move {
            let reconnect_fut = async {
                let verified_root = backend.connect_and_verify().await?;
                let (resolved_path, entries) = list_dir_with_reconnect_fallback(
                    backend.as_ref(),
                    &current_remote_path,
                    &verified_root,
                )
                .await?;
                Ok::<_, anyhow::Error>((backend, resolved_path, entries))
            };
            let res = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("Reconnect cancelled")),
                r = reconnect_fut => r,
            };
            let _ = tx.send(res);
        });
        self.tabs[tab_idx]
            .connect_tracker
            .attach_abort_handle(attempt_id, join_handle.abort_handle());

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update_in(cx, |ws, window, cx| {
                    let t = i18n();
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tab.is_connected {
                            tab.is_reconnecting_remote = false;
                            return;
                        }
                        if !tab.connect_tracker.finish_if_current(attempt_id) {
                            return;
                        }
                        tab.is_reconnecting_remote = false;
                        match result {
                            Ok((backend, resolved_path, entries)) => {
                                if let Some(new_sec) = backend.exported_secret() {
                                    tab.form.secret_input.update(cx, |s, cx| {
                                        s.set_value(new_sec.clone(), window, cx)
                                    });
                                    if let Some(bm_id) = tab.form.bookmark_id {
                                        let _ = ws.bookmark_store.set_secret(bm_id, &new_sec);
                                    }
                                }
                                tab.connected_protocol = Some(protocol_kind);
                                tab.remote_backend = Some(backend);
                                tab.remote_listing = None;
                                tab.remote_delete = None;
                                tab.remote_shown_path = resolved_path.clone();
                                tab.remote_path = resolved_path.clone();
                                tab.remote_path_input.update(cx, |s, cx| {
                                    s.set_value(resolved_path, window, cx)
                                });
                                tab.remote_entries = entries;
                                prune_selection_against_entries(
                                    &mut tab.selected_remote_paths,
                                    &mut tab.selected_remote_path,
                                    &tab.remote_entries,
                                );
                                tab.remote_error_banner = None;
                                tab.rebuild_visible_cache(false, cx);
                                tab.status_message = Some(t.msg_reconnected_ok());
                            }
                            Err(e) => {
                                let clean = format_single_line_status(&format!("{e}"));
                                tab.remote_error_banner = Some(clean.clone());
                                tab.status_message = Some(t.msg_remote_conn_lost(&clean));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn dismiss_remote_error_banner(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.remote_error_banner = None;
            cx.notify();
        }
    }

    pub fn disconnect_tab(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let t = i18n();
        let tab = &mut self.tabs[tab_idx];
        let _ = tab.connect_tracker.cancel_current();
        tab.is_connected = false;
        tab.is_reconnecting_remote = false;
        tab.remote_error_banner = None;
        tab.remote_backend = None;
        tab.connected_protocol = None;
        tab.remote_listing = None;
        tab.remote_delete = None;
        tab.remote_entries.clear();
        sync_pane_selection(
            &mut tab.selected_remote_paths,
            &mut tab.selected_remote_path,
            Vec::new(),
        );
        tab.remote_inline_action = None;
        tab.rebuild_visible_cache(false, cx);
        tab.title = t.default_tab_title().to_string();
        tab.status_message = None;
        self.native_file_list_host.hide_all();
        cx.notify();
    }

    pub fn set_selected_paths(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        paths: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[tab_idx];
        if is_local {
            sync_pane_selection(
                &mut tab.selected_local_paths,
                &mut tab.selected_local_path,
                paths,
            );
        } else {
            sync_pane_selection(
                &mut tab.selected_remote_paths,
                &mut tab.selected_remote_path,
                paths,
            );
        }
        cx.notify();
    }

    pub fn select_entry(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.set_selected_paths(tab_idx, is_local, path.into_iter().collect(), cx);
    }

    pub fn selected_entry(&self, tab_idx: usize, is_local: bool) -> Option<FileEntry> {
        let tab = &self.tabs[tab_idx];
        let target = if is_local {
            tab.selected_local_path.as_deref()?
        } else {
            tab.selected_remote_path.as_deref()?
        };
        let list = if is_local {
            &tab.local_entries
        } else {
            &tab.remote_entries
        };
        list.iter().find(|e| e.path == target).cloned()
    }

    pub fn selected_entries(&self, tab_idx: usize, is_local: bool) -> Vec<FileEntry> {
        let tab = &self.tabs[tab_idx];
        let (paths, list) = if is_local {
            (&tab.selected_local_paths, &tab.local_entries)
        } else {
            (&tab.selected_remote_paths, &tab.remote_entries)
        };
        paths
            .iter()
            .filter_map(|p| list.iter().find(|e| e.path == *p).cloned())
            .collect()
    }

    pub fn open_new_folder_prompt(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.native_file_list_host.hide_all();
        let tab = &mut self.tabs[tab_idx];
        if is_local {
            tab.remote_inline_action = None;
            tab.local_action_input.update(cx, |s, cx| {
                s.set_value("", window, cx);
                s.focus(window, cx);
            });
            tab.local_inline_action = Some(PaneInlineAction::NewFolder);
        } else {
            tab.local_inline_action = None;
            tab.remote_action_input.update(cx, |s, cx| {
                s.set_value("", window, cx);
                s.focus(window, cx);
            });
            tab.remote_inline_action = Some(PaneInlineAction::NewFolder);
        }
        cx.notify();
    }

    pub fn open_rename_prompt(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(entry.kind, FileKind::Bucket) {
            self.tabs[tab_idx].status_message = Some(i18n().msg_bucket_cannot_rename());
            cx.notify();
            return;
        }
        self.native_file_list_host.hide_all();
        let tab = &mut self.tabs[tab_idx];
        let action = PaneInlineAction::Rename {
            original_name: entry.name.clone(),
            original_path: entry.path.clone(),
        };
        if is_local {
            tab.remote_inline_action = None;
            sync_pane_selection(
                &mut tab.selected_local_paths,
                &mut tab.selected_local_path,
                vec![entry.path.clone()],
            );
            tab.local_action_input.update(cx, |s, cx| {
                s.set_value(entry.name.clone(), window, cx);
                s.focus(window, cx);
            });
            tab.local_inline_action = Some(action);
        } else {
            tab.local_inline_action = None;
            sync_pane_selection(
                &mut tab.selected_remote_paths,
                &mut tab.selected_remote_path,
                vec![entry.path.clone()],
            );
            tab.remote_action_input.update(cx, |s, cx| {
                s.set_value(entry.name.clone(), window, cx);
                s.focus(window, cx);
            });
            tab.remote_inline_action = Some(action);
        }
        cx.notify();
    }

    pub fn open_delete_confirm(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        entry: &FileEntry,
        cx: &mut Context<Self>,
    ) {
        if matches!(entry.kind, FileKind::Bucket) {
            return;
        }
        if self.tabs[tab_idx].delete_op(is_local).is_some() {
            self.tabs[tab_idx].status_message = Some(i18n().msg_delete_already_in_progress());
            cx.notify();
            return;
        }
        self.native_file_list_host.hide_all();
        let tab = &mut self.tabs[tab_idx];
        let action = PaneInlineAction::ConfirmDelete {
            entry: entry.clone(),
        };
        if is_local {
            tab.remote_inline_action = None;
            sync_pane_selection(
                &mut tab.selected_local_paths,
                &mut tab.selected_local_path,
                vec![entry.path.clone()],
            );
            tab.local_inline_action = Some(action);
        } else {
            tab.local_inline_action = None;
            sync_pane_selection(
                &mut tab.selected_remote_paths,
                &mut tab.selected_remote_path,
                vec![entry.path.clone()],
            );
            tab.remote_inline_action = Some(action);
        }
        cx.notify();
    }

    pub fn open_delete_selected_confirm(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        cx: &mut Context<Self>,
    ) {
        if self.tabs[tab_idx].delete_op(is_local).is_some() {
            self.tabs[tab_idx].status_message = Some(i18n().msg_delete_already_in_progress());
            cx.notify();
            return;
        }
        let deletable: Vec<FileEntry> = self
            .selected_entries(tab_idx, is_local)
            .into_iter()
            .filter(|e| !matches!(e.kind, FileKind::Bucket))
            .collect();
        if deletable.is_empty() {
            return;
        }
        if deletable.len() == 1 {
            self.open_delete_confirm(tab_idx, is_local, &deletable[0], cx);
            return;
        }
        self.native_file_list_host.hide_all();
        let tab = &mut self.tabs[tab_idx];
        let action = PaneInlineAction::ConfirmBatchDelete { entries: deletable };
        if is_local {
            tab.remote_inline_action = None;
            tab.local_inline_action = Some(action);
        } else {
            tab.local_inline_action = None;
            tab.remote_inline_action = Some(action);
        }
        cx.notify();
    }

    pub fn cancel_inline_action(&mut self, tab_idx: usize, is_local: bool, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[tab_idx];
        if is_local {
            tab.local_inline_action = None;
        } else {
            tab.remote_inline_action = None;
        }
        cx.notify();
    }

    pub fn submit_inline_action(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action = if is_local {
            self.tabs[tab_idx].local_inline_action.take()
        } else {
            self.tabs[tab_idx].remote_inline_action.take()
        };
        let Some(action) = action else {
            return;
        };

        match action {
            PaneInlineAction::NewFolder => {
                let name = if is_local {
                    self.tabs[tab_idx]
                        .local_action_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string()
                } else {
                    self.tabs[tab_idx]
                        .remote_action_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string()
                };
                self.tabs[tab_idx]
                    .new_folder_input
                    .update(cx, |s, cx| s.set_value(name, window, cx));
                self.create_folder(tab_idx, is_local, window, cx);
            }
            PaneInlineAction::Rename {
                original_name,
                original_path,
            } => {
                let new_name = if is_local {
                    self.tabs[tab_idx]
                        .local_action_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string()
                } else {
                    self.tabs[tab_idx]
                        .remote_action_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string()
                };
                self.tabs[tab_idx]
                    .new_folder_input
                    .update(cx, |s, cx| s.set_value(new_name, window, cx));
                let dummy = FileEntry {
                    name: original_name,
                    path: original_path,
                    kind: FileKind::File,
                    size: 0,
                    modified_unix: None,
                    permissions: None,
                };
                self.rename_entry(tab_idx, is_local, &dummy, window, cx);
            }
            PaneInlineAction::ConfirmDelete { entry } => {
                self.delete_entry(tab_idx, is_local, &entry, window, cx);
            }
            PaneInlineAction::ConfirmBatchDelete { entries } => {
                self.delete_entries(tab_idx, is_local, entries, window, cx);
            }
        }
    }

    pub fn jump_to_path(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_local {
            let tab = &mut self.tabs[tab_idx];
            tab.local_path = path;
            tab.local_path_editing = false;
            sync_pane_selection(
                &mut tab.selected_local_paths,
                &mut tab.selected_local_path,
                Vec::new(),
            );
            tab.rebuild_visible_cache(true, cx);
            self.refresh_local_pane(tab_idx, window, cx);
        } else {
            let tab = &mut self.tabs[tab_idx];
            tab.remote_path = path;
            tab.remote_path_editing = false;
            sync_pane_selection(
                &mut tab.selected_remote_paths,
                &mut tab.selected_remote_path,
                Vec::new(),
            );
            tab.rebuild_visible_cache(false, cx);
            self.refresh_remote_pane(tab_idx, window, cx);
        }
    }

    /// Registers a new in-flight listing (aborting any previous one for the
    /// pane) and schedules its delayed reveal + elapsed-time ticks.
    fn install_pane_listing(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        target_path: String,
        abort_handle: tokio::task::AbortHandle,
        cx: &mut Context<Self>,
    ) -> u64 {
        let tab = &mut self.tabs[tab_idx];
        tab.listing_generation += 1;
        let generation = tab.listing_generation;
        let tab_id = tab.id;
        // Re-listing the same target (refresh click, transfer watcher) restarts
        // the request but keeps the user-visible clock running.
        let (started_at, revealed) = tab
            .listing(is_local)
            .filter(|l| l.target_path == target_path)
            .map(|l| (l.started_at, l.revealed))
            .unwrap_or_else(|| (std::time::Instant::now(), false));
        // Replacing the slot drops (and aborts) any previous listing.
        *tab.listing_slot(is_local) = Some(PaneListing {
            generation,
            target_path,
            started_at,
            revealed,
            abort_handle,
        });

        cx.spawn(async move |this, cx| {
            let mut delay = PANE_LISTING_REVEAL_DELAY;
            loop {
                cx.background_executor().timer(delay).await;
                let still_loading = this
                    .update(cx, |ws, cx| {
                        let Some(listing) = ws
                            .tabs
                            .iter_mut()
                            .find(|t| t.id == tab_id)
                            .and_then(|t| t.listing_slot(is_local).as_mut())
                            .filter(|l| l.generation == generation)
                        else {
                            return false;
                        };
                        listing.revealed = true;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !still_loading {
                    break;
                }
                // Re-render once a second so the elapsed counter advances.
                delay = std::time::Duration::from_secs(1);
            }
        })
        .detach();
        generation
    }

    /// Aborts the pane's in-flight listing and returns the breadcrumb to the
    /// directory whose entries are still on screen.
    pub fn cancel_pane_listing(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        let Some(_listing) = tab.listing_slot(is_local).take() else {
            return;
        };
        let restored = if is_local {
            tab.local_path = tab.local_shown_path.clone();
            tab.local_path_editing = false;
            tab.local_path.clone()
        } else {
            tab.remote_path = tab.remote_shown_path.clone();
            tab.remote_path_editing = false;
            tab.remote_path.clone()
        };
        let input = if is_local {
            tab.local_path_input.clone()
        } else {
            tab.remote_path_input.clone()
        };
        input.update(cx, |s, cx| s.set_value(restored.clone(), window, cx));
        tab.status_message = Some(i18n().msg_dir_load_cancelled());
        if is_local && !matches!(restored.as_str(), "" | "/" | "\\") {
            let _ = self.preferences_store.set_last_local_dir(restored);
        }
        cx.notify();
    }

    /// Registers a new in-flight deletion for one pane and schedules its
    /// delayed reveal + periodic progress tick.
    fn install_pane_delete(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        origin_path: String,
        dir_targets: Vec<String>,
        total_targets: usize,
        cx: &mut Context<Self>,
    ) -> (u64, Arc<PaneDeleteProgress>, CancellationToken) {
        let tab = &mut self.tabs[tab_idx];
        tab.delete_generation = tab.delete_generation.wrapping_add(1);
        if tab.delete_generation == 0 {
            tab.delete_generation = 1;
        }
        let generation = tab.delete_generation;
        let tab_id = tab.id;
        let progress = Arc::new(PaneDeleteProgress::new(total_targets));
        let cancel = CancellationToken::new();

        *tab.delete_slot(is_local) = Some(PaneDeleteOp {
            generation,
            origin_path,
            dir_targets,
            started_at: std::time::Instant::now(),
            revealed: false,
            progress: Arc::clone(&progress),
            cancel: cancel.clone(),
        });

        cx.spawn(async move |this, cx| {
            let mut delay = PANE_LISTING_REVEAL_DELAY;
            loop {
                cx.background_executor().timer(delay).await;
                let still_deleting = this
                    .update(cx, |ws, cx| {
                        let Some(op) = ws
                            .tabs
                            .iter_mut()
                            .find(|t| t.id == tab_id)
                            .and_then(|t| t.delete_slot(is_local).as_mut())
                            .filter(|d| d.generation == generation)
                        else {
                            return false;
                        };
                        op.revealed = true;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !still_deleting {
                    break;
                }
                delay = PANE_DELETE_TICK_INTERVAL;
            }
        })
        .detach();

        (generation, progress, cancel)
    }

    /// Cancels an active pane deletion immediately, reports items removed so far,
    /// and silently refreshes the pane if it still views the affected directory.
    pub fn cancel_pane_delete(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        let Some(op) = tab.delete_slot(is_local).take() else {
            return;
        };
        let deleted = op.progress.deleted_items.load(Ordering::Relaxed);
        op.progress
            .cancelled_snapshot
            .store(deleted, Ordering::Relaxed);
        let origin_path = op.origin_path.clone();
        let dir_targets = op.dir_targets.clone();
        // Dropping `op` triggers `CancellationToken::cancel()`.
        drop(op);

        tab.status_message = Some(i18n().msg_delete_cancelled(deleted));
        self.trigger_post_delete_refresh(tab_idx, is_local, &origin_path, &dir_targets, cx);
        cx.notify();
    }

    /// Cancels the highest-priority pending operation in the pane: deletion first,
    /// otherwise directory listing.
    pub fn cancel_pane_pending_op(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        if tab.delete_op(is_local).is_some() {
            self.cancel_pane_delete(tab_idx, is_local, cx);
        } else if tab.listing(is_local).is_some() {
            self.cancel_pane_listing(tab_idx, is_local, window, cx);
        }
    }

    fn trigger_post_delete_refresh(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        origin_path: &str,
        dir_targets: &[String],
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        let current_path = if is_local {
            tab.local_path.as_str()
        } else {
            tab.remote_path.as_str()
        };
        let opts = match resolve_post_delete_refresh_plan(
            current_path,
            origin_path,
            dir_targets,
            is_local,
        ) {
            PostDeleteRefreshPlan::Skip => return,
            PostDeleteRefreshPlan::RefreshCurrent => PaneListRefreshOptions {
                preserve_status: true,
                fallback_origin_path: None,
            },
            PostDeleteRefreshPlan::RefreshCurrentWithFallback(fallback) => {
                PaneListRefreshOptions {
                    preserve_status: true,
                    fallback_origin_path: Some(fallback),
                }
            }
        };
        if is_local {
            self.spawn_local_list_with_options(tab_idx, opts, cx);
        } else {
            self.spawn_remote_list_with_options(tab_idx, opts, cx);
        }
    }

    fn spawn_local_list(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        self.spawn_local_list_with_options(tab_idx, PaneListRefreshOptions::default(), cx);
    }

    fn spawn_local_list_with_options(
        &mut self,
        tab_idx: usize,
        opts: PaneListRefreshOptions,
        cx: &mut Context<Self>,
    ) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let path = self.tabs[tab_idx].local_path.clone();
        let backend = self.tabs[tab_idx].local_backend.clone();
        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        let task_path = path.clone();
        let fallback_origin = opts.fallback_origin_path.clone();
        let preserve_status = opts.preserve_status;
        let join_handle = tokio_runtime().spawn(async move {
            let path = task_path;
            match backend.list_dir(&path).await {
                Ok(entries) => {
                    let _ = tx.send(Ok((entries, None)));
                }
                Err(primary_err) => {
                    if let Some(origin) = fallback_origin
                        && origin != path
                        && let Ok(origin_entries) = backend.list_dir(&origin).await
                    {
                        let _ = tx.send(Ok((origin_entries, Some(origin))));
                        return;
                    }
                    let fallback = LocalFileSystem::initial_local_dir();
                    if path != fallback {
                        if let Ok(fallback_entries) = backend.list_dir(&fallback).await {
                            let _ = tx.send(Ok((fallback_entries, Some(fallback))));
                            return;
                        }
                    }
                    let _ = tx.send(Err(primary_err));
                }
            }
        });
        let generation =
            self.install_pane_listing(tab_idx, true, path.clone(), join_handle.abort_handle(), cx);

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tab.finish_listing(true, generation) {
                            return;
                        }
                        match res {
                            Ok((entries, fallback_opt)) => {
                                if let Some(fallback_dir) = fallback_opt {
                                    tab.local_path = fallback_dir.clone();
                                    tab.local_shown_path = fallback_dir.clone();
                                    if !preserve_status {
                                        tab.status_message =
                                            Some(i18n().msg_local_dir_fallback(&fallback_dir));
                                    }
                                    if !matches!(fallback_dir.as_str(), "" | "/" | "\\") {
                                        let _ = ws.preferences_store.set_last_local_dir(fallback_dir);
                                    }
                                } else {
                                    tab.local_shown_path = path;
                                }
                                tab.local_entries = entries;
                                prune_selection_against_entries(
                                    &mut tab.selected_local_paths,
                                    &mut tab.selected_local_path,
                                    &tab.local_entries,
                                );
                                tab.rebuild_visible_cache(true, cx);
                            }
                            Err(e) => {
                                if !preserve_status {
                                    tab.status_message = Some(format!("{e}"));
                                }
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn spawn_remote_list(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        self.spawn_remote_list_with_options(tab_idx, PaneListRefreshOptions::default(), cx);
    }

    fn spawn_remote_list_with_options(
        &mut self,
        tab_idx: usize,
        opts: PaneListRefreshOptions,
        cx: &mut Context<Self>,
    ) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let Some(backend) = self.tabs[tab_idx].remote_backend.clone() else {
            return;
        };
        let path = self.tabs[tab_idx].remote_path.clone();
        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        let task_path = path.clone();
        let fallback_origin = opts.fallback_origin_path.clone();
        let preserve_status = opts.preserve_status;
        let join_handle = tokio_runtime().spawn(async move {
            match backend.list_dir(&task_path).await {
                Ok(entries) => {
                    let _ = tx.send(Ok((entries, None)));
                }
                Err(primary_err) => {
                    if let Some(origin) = fallback_origin
                        && origin != task_path
                        && let Ok(origin_entries) = backend.list_dir(&origin).await
                    {
                        let _ = tx.send(Ok((origin_entries, Some(origin))));
                        return;
                    }
                    let _ = tx.send(Err(primary_err));
                }
            }
        });
        let generation =
            self.install_pane_listing(tab_idx, false, path.clone(), join_handle.abort_handle(), cx);

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    let t = i18n();
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !tab.finish_listing(false, generation) {
                            return;
                        }
                        match res {
                            Ok((entries, fallback_opt)) => {
                                if let Some(fallback_dir) = fallback_opt {
                                    tab.remote_path = fallback_dir.clone();
                                    tab.remote_shown_path = fallback_dir;
                                } else {
                                    tab.remote_shown_path = path;
                                }
                                tab.remote_entries = entries;
                                tab.remote_error_banner = None;
                                prune_selection_against_entries(
                                    &mut tab.selected_remote_paths,
                                    &mut tab.selected_remote_path,
                                    &tab.remote_entries,
                                );
                                tab.rebuild_visible_cache(false, cx);
                                if !preserve_status {
                                    tab.status_message = Some(t.msg_remote_dir_synced());
                                }
                            }
                            Err(e) => {
                                let clean = format_single_line_status(&format!("{e}"));
                                tab.remote_error_banner = Some(clean.clone());
                                if !preserve_status {
                                    tab.status_message = Some(t.msg_remote_conn_lost(&clean));
                                }
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn refresh_local_pane(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.tabs[tab_idx].local_path.clone();
        let (effective_path, fell_back) = ensure_valid_local_dir_or_fallback(&current);
        if fell_back {
            self.tabs[tab_idx].local_path = effective_path.clone();
            self.tabs[tab_idx].status_message =
                Some(i18n().msg_local_dir_fallback(&effective_path));
        }
        let is_virtual_drive_root = matches!(effective_path.as_str(), "" | "/" | "\\");
        if !is_virtual_drive_root {
            let _ = self
                .preferences_store
                .set_last_local_dir(effective_path.clone());
        }
        self.tabs[tab_idx]
            .local_path_input
            .update(cx, |s, cx| s.set_value(effective_path, window, cx));
        self.spawn_local_list(tab_idx, cx);
    }

    pub fn refresh_remote_pane(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.tabs[tab_idx].remote_path.clone();
        self.tabs[tab_idx]
            .remote_path_input
            .update(cx, |s, cx| s.set_value(path, window, cx));
        self.spawn_remote_list(tab_idx, cx);
    }

    pub fn navigate_up(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_local {
            if let Some(parent) = parent_local_or_remote(&self.tabs[tab_idx].local_path, true) {
                let tab = &mut self.tabs[tab_idx];
                tab.local_path = parent;
                sync_pane_selection(
                    &mut tab.selected_local_paths,
                    &mut tab.selected_local_path,
                    Vec::new(),
                );
                tab.local_inline_action = None;
                tab.rebuild_visible_cache(true, cx);
                self.refresh_local_pane(tab_idx, window, cx);
            }
        } else if let Some(parent) = parent_local_or_remote(&self.tabs[tab_idx].remote_path, false)
        {
            let tab = &mut self.tabs[tab_idx];
            tab.remote_path = parent;
            sync_pane_selection(
                &mut tab.selected_remote_paths,
                &mut tab.selected_remote_path,
                Vec::new(),
            );
            tab.remote_inline_action = None;
            tab.rebuild_visible_cache(false, cx);
            self.refresh_remote_pane(tab_idx, window, cx);
        }
    }

    pub fn enter_directory(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !entry.kind.is_dir_like() {
            return;
        }
        if is_local {
            let tab = &mut self.tabs[tab_idx];
            tab.local_path = entry.path.clone();
            sync_pane_selection(
                &mut tab.selected_local_paths,
                &mut tab.selected_local_path,
                Vec::new(),
            );
            tab.local_inline_action = None;
            tab.rebuild_visible_cache(true, cx);
            self.refresh_local_pane(tab_idx, window, cx);
        } else {
            let tab = &mut self.tabs[tab_idx];
            tab.remote_path = entry.path.clone();
            sync_pane_selection(
                &mut tab.selected_remote_paths,
                &mut tab.selected_remote_path,
                Vec::new(),
            );
            tab.remote_inline_action = None;
            tab.rebuild_visible_cache(false, cx);
            self.refresh_remote_pane(tab_idx, window, cx);
        }
    }

    pub fn create_folder(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder_name = self.tabs[tab_idx]
            .new_folder_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if folder_name.is_empty() {
            return;
        }

        let (backend, target) = if is_local {
            (
                self.tabs[tab_idx].local_backend.clone(),
                join_local_or_remote(&self.tabs[tab_idx].local_path, &folder_name, true),
            )
        } else {
            let Some(remote) = self.tabs[tab_idx].remote_backend.clone() else {
                return;
            };
            (
                remote,
                join_local_or_remote(&self.tabs[tab_idx].remote_path, &folder_name, false),
            )
        };

        self.tabs[tab_idx]
            .new_folder_input
            .update(cx, |s, cx| s.set_value("", window, cx));

        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        tokio_runtime().spawn(async move {
            let res = backend.create_dir(&target).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    if let Some(idx) = ws.tabs.iter().position(|t| t.id == tab_id) {
                        match res {
                            Ok(()) => {
                                if is_local {
                                    ws.spawn_local_list(idx, cx);
                                } else {
                                    ws.spawn_remote_list(idx, cx);
                                }
                            }
                            Err(e) => {
                                let clean = format_single_line_status(&format!("{e}"));
                                if !is_local {
                                    ws.tabs[idx].remote_error_banner = Some(clean.clone());
                                }
                                ws.tabs[idx].status_message = Some(clean);
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn commit_inline_rename(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        original_path: &str,
        new_name: &str,
        cx: &mut Context<Self>,
    ) {
        let entries = if is_local {
            &self.tabs[tab_idx].local_entries
        } else {
            &self.tabs[tab_idx].remote_entries
        };
        if entries
            .iter()
            .any(|e| e.path == original_path && matches!(e.kind, FileKind::Bucket))
        {
            self.tabs[tab_idx].status_message = Some(i18n().msg_bucket_cannot_rename());
            cx.notify();
            return;
        }

        let target_path = match resolve_rename_target_path(original_path, new_name, is_local) {
            Ok(p) => p,
            Err(e) => {
                self.tabs[tab_idx].status_message = Some(format!("{e}"));
                cx.notify();
                return;
            }
        };

        let backend = if is_local {
            self.tabs[tab_idx].local_backend.clone()
        } else {
            let Some(remote) = self.tabs[tab_idx].remote_backend.clone() else {
                return;
            };
            remote
        };

        let src_path = original_path.to_string();
        let dst_for_select = target_path.clone();
        let tab_id = self.tabs[tab_idx].id;
        let (tx, rx) = futures::channel::oneshot::channel();
        tokio_runtime().spawn(async move {
            let res = backend.rename(&src_path, &target_path).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    if let Some(idx) = ws.tabs.iter().position(|t| t.id == tab_id) {
                        match res {
                            Ok(()) => {
                                ws.set_selected_paths(idx, is_local, vec![dst_for_select], cx);
                                if is_local {
                                    ws.spawn_local_list(idx, cx);
                                } else {
                                    ws.spawn_remote_list(idx, cx);
                                }
                            }
                            Err(e) => {
                                let clean = format_single_line_status(&format!("{e}"));
                                if !is_local {
                                    ws.tabs[idx].remote_error_banner = Some(clean.clone());
                                }
                                ws.tabs[idx].status_message = Some(clean);
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn rename_entry(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_name = self.tabs[tab_idx]
            .new_folder_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        self.tabs[tab_idx]
            .new_folder_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.commit_inline_rename(tab_idx, is_local, &entry.path, &new_name, cx);
    }

    pub fn delete_entry(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_entries(tab_idx, is_local, vec![entry.clone()], window, cx);
    }

    pub fn delete_entries(
        &mut self,
        tab_idx: usize,
        is_local: bool,
        entries: Vec<FileEntry>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs[tab_idx].delete_op(is_local).is_some() {
            self.tabs[tab_idx].status_message = Some(i18n().msg_delete_already_in_progress());
            cx.notify();
            return;
        }
        let targets: Vec<(String, bool)> = entries
            .into_iter()
            .filter(|e| !matches!(e.kind, FileKind::Bucket))
            .map(|e| (e.path, matches!(e.kind, FileKind::Directory)))
            .collect();
        if targets.is_empty() {
            return;
        }

        let backend = if is_local {
            self.tabs[tab_idx].local_backend.clone()
        } else {
            let Some(remote) = self.tabs[tab_idx].remote_backend.clone() else {
                return;
            };
            remote
        };

        let origin_path = if is_local {
            self.tabs[tab_idx].local_path.clone()
        } else {
            self.tabs[tab_idx].remote_path.clone()
        };
        let dir_targets: Vec<String> = targets
            .iter()
            .filter(|(_, is_dir)| *is_dir)
            .map(|(p, _)| p.clone())
            .collect();
        let target_count = targets.len();

        self.set_selected_paths(tab_idx, is_local, Vec::new(), cx);
        let (generation, progress, cancel) = self.install_pane_delete(
            tab_idx,
            is_local,
            origin_path.clone(),
            dir_targets.clone(),
            target_count,
            cx,
        );
        self.tabs[tab_idx].status_message = Some(i18n().msg_deleting_items(target_count));
        cx.notify();

        let tab_id = self.tabs[tab_idx].id;
        let origin_remote_backend = (!is_local).then(|| Arc::downgrade(&backend));
        let progress_for_task = Arc::clone(&progress);
        let (tx, rx) = futures::channel::oneshot::channel();
        tokio_runtime().spawn(async move {
            let outcome =
                execute_batch_delete_targets(backend, targets, progress_for_task, cancel).await;
            let _ = tx.send(outcome);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(outcome) = rx.await {
                let _ = this.update(cx, |ws, cx| {
                    let t = i18n();
                    if let Some(idx) = ws.tabs.iter().position(|tab| tab.id == tab_id) {
                        if !is_same_remote_backend(
                            ws.tabs[idx].remote_backend.as_ref(),
                            origin_remote_backend.as_ref(),
                        ) {
                            return;
                        }
                        if ws.tabs[idx].finish_delete(is_local, generation) {
                            ws.tabs[idx].status_message = Some(if let Some(err) = outcome.first_err
                            {
                                let clean = format_single_line_status(&err);
                                t.msg_delete_failed(outcome.deleted_items, &clean)
                            } else if outcome.cancelled {
                                t.msg_delete_cancelled(outcome.deleted_items)
                            } else {
                                t.msg_delete_completed(outcome.deleted_items)
                            });
                            ws.trigger_post_delete_refresh(
                                idx,
                                is_local,
                                &origin_path,
                                &dir_targets,
                                cx,
                            );
                        } else {
                            let cancelled_snap =
                                progress.cancelled_snapshot.load(Ordering::Relaxed);
                            if should_reconcile_trailing_cancelled_delete(
                                cancelled_snap,
                                outcome.deleted_items,
                            ) {
                                let prev_cancel_msg = t.msg_delete_cancelled(cancelled_snap);
                                if ws.tabs[idx].status_message.as_deref()
                                    == Some(prev_cancel_msg.as_str())
                                {
                                    ws.tabs[idx].status_message =
                                        Some(t.msg_delete_cancelled(outcome.deleted_items));
                                }
                                ws.trigger_post_delete_refresh(
                                    idx,
                                    is_local,
                                    &origin_path,
                                    &dir_targets,
                                    cx,
                                );
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn enqueue_file_transfer(
        &mut self,
        tab_idx: usize,
        from_local: bool,
        entry: &FileEntry,
        cx: &mut Context<Self>,
    ) {
        let dest_base_dir = if from_local {
            self.tabs[tab_idx].remote_path.clone()
        } else {
            self.tabs[tab_idx].local_path.clone()
        };
        self.enqueue_file_transfer_to_dir(tab_idx, from_local, entry, &dest_base_dir, cx);
    }

    pub fn enqueue_file_transfer_to_dir(
        &mut self,
        tab_idx: usize,
        from_local: bool,
        entry: &FileEntry,
        dest_base_dir: &str,
        cx: &mut Context<Self>,
    ) {
        if matches!(entry.kind, FileKind::Bucket) {
            return;
        }
        if !from_local && cfg!(windows) && dest_base_dir.trim() == "/" {
            return;
        }
        let Some(remote_backend) = self.tabs[tab_idx].remote_backend.clone() else {
            return;
        };
        let local_backend = self.tabs[tab_idx].local_backend.clone();
        self.drawer_expanded = true;

        if matches!(entry.kind, FileKind::Directory) {
            let mgr = self.transfer_manager.clone();
            let src_path = entry.path.clone();
            let (direction, src_b, dst_b, dst_path, src_local, dst_local) = if from_local {
                (
                    TransferDirection::Upload,
                    local_backend,
                    remote_backend,
                    join_local_or_remote(dest_base_dir, &entry.name, false),
                    true,
                    false,
                )
            } else {
                (
                    TransferDirection::Download,
                    remote_backend,
                    local_backend,
                    join_local_or_remote(dest_base_dir, &entry.name, true),
                    false,
                    true,
                )
            };
            let tab_id = self.tabs[tab_idx].id;
            let (tx, rx) = futures::channel::oneshot::channel();
            tokio_runtime().spawn(async move {
                let res = mgr
                    .enqueue_directory_recursive(
                        direction, src_b, src_path, src_local, dst_b, dst_path, dst_local,
                    )
                    .await;
                let _ = tx.send(res);
            });

            cx.spawn(async move |this, cx| {
                if let Ok(res) = rx.await {
                    let _ = this.update(cx, |ws, cx| {
                        if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                            if let Err(e) = res {
                                tab.status_message = Some(format!("{e}"));
                            }
                        }
                        cx.notify();
                    });
                }
            })
            .detach();
            cx.notify();
            return;
        }

        if from_local {
            let dest_path = join_local_or_remote(dest_base_dir, &entry.name, false);
            self.transfer_manager.enqueue(
                TransferDirection::Upload,
                local_backend,
                entry.path.clone(),
                remote_backend,
                dest_path,
                entry.name.clone(),
                entry.size,
            );
        } else {
            let dest_path = join_local_or_remote(dest_base_dir, &entry.name, true);
            self.transfer_manager.enqueue(
                TransferDirection::Download,
                remote_backend,
                entry.path.clone(),
                local_backend,
                dest_path,
                entry.name.clone(),
                entry.size,
            );
        }
        cx.notify();
    }

    pub fn enqueue_selected_transfers(
        &mut self,
        tab_idx: usize,
        from_local: bool,
        cx: &mut Context<Self>,
    ) {
        let entries = self.selected_entries(tab_idx, from_local);
        for entry in entries {
            if !matches!(entry.kind, FileKind::Bucket) {
                self.enqueue_file_transfer(tab_idx, from_local, &entry, cx);
            }
        }
    }

    pub fn toggle_show_hidden(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[tab_idx];
        tab.show_hidden = !tab.show_hidden;
        tab.rebuild_visible_cache(true, cx);
        tab.rebuild_visible_cache(false, cx);
        cx.notify();
    }

    pub fn toggle_sort(&mut self, tab_idx: usize, col: SortColumn, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[tab_idx];
        if tab.sort_column == col {
            tab.sort_ascending = !tab.sort_ascending;
        } else {
            tab.sort_column = col;
            tab.sort_ascending = true;
        }
        tab.rebuild_visible_cache(true, cx);
        tab.rebuild_visible_cache(false, cx);
        cx.notify();
    }

    pub fn handle_native_pane_events(
        &mut self,
        tab_idx: usize,
        events: Vec<NativePaneEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tab_idx >= self.tabs.len() {
            return;
        }

        for event in events {
            match event {
                NativePaneEvent::SelectionChanged {
                    is_local,
                    selected_paths,
                } => {
                    self.set_selected_paths(tab_idx, is_local, selected_paths, cx);
                }
                NativePaneEvent::ActivateEntry { is_local, entry } => {
                    self.set_selected_paths(tab_idx, is_local, vec![entry.path.clone()], cx);
                    if entry.kind.is_dir_like() {
                        self.enter_directory(tab_idx, is_local, &entry, window, cx);
                    } else {
                        self.enqueue_file_transfer(tab_idx, is_local, &entry, cx);
                    }
                }
                NativePaneEvent::NavigateUp { is_local } => {
                    self.navigate_up(tab_idx, is_local, window, cx);
                }
                NativePaneEvent::CancelPending { is_local } => {
                    self.cancel_pane_pending_op(tab_idx, is_local, window, cx);
                }
                NativePaneEvent::SortChanged {
                    is_local: _,
                    column,
                } => {
                    self.toggle_sort(tab_idx, column, cx);
                }
                NativePaneEvent::InlineRenameCommitted {
                    is_local,
                    original_path,
                    new_name,
                } => {
                    self.commit_inline_rename(tab_idx, is_local, &original_path, &new_name, cx);
                }
                NativePaneEvent::ContextMenuCommand { is_local, action } => match action {
                    NativeContextMenuAction::TransferSelected => {
                        self.enqueue_selected_transfers(tab_idx, is_local, cx);
                    }
                    NativeContextMenuAction::OpenSelected => {
                        let selected = self.selected_entries(tab_idx, is_local);
                        if selected.len() == 1 && selected[0].kind.is_dir_like() {
                            self.enter_directory(tab_idx, is_local, &selected[0], window, cx);
                        } else {
                            self.enqueue_selected_transfers(tab_idx, is_local, cx);
                        }
                    }
                    NativeContextMenuAction::RenameSelected => {
                        if let Some(primary) = self.selected_entry(tab_idx, is_local) {
                            self.open_rename_prompt(tab_idx, is_local, &primary, window, cx);
                        }
                    }
                    NativeContextMenuAction::NewFolder => {
                        self.open_new_folder_prompt(tab_idx, is_local, window, cx);
                    }
                    NativeContextMenuAction::DeleteSelected => {
                        self.open_delete_selected_confirm(tab_idx, is_local, cx);
                    }
                    NativeContextMenuAction::CopySelectedPath => {
                        let paths = if is_local {
                            &self.tabs[tab_idx].selected_local_paths
                        } else {
                            &self.tabs[tab_idx].selected_remote_paths
                        };
                        if !paths.is_empty() {
                            cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
                        }
                    }
                    NativeContextMenuAction::CopyRemoteUrl(kind) => {
                        if !is_local {
                            self.copy_selected_remote_urls(tab_idx, kind, cx);
                        }
                    }
                    NativeContextMenuAction::Refresh => {
                        if is_local {
                            self.refresh_local_pane(tab_idx, window, cx);
                        } else {
                            self.refresh_remote_pane(tab_idx, window, cx);
                        }
                    }
                    NativeContextMenuAction::RevealInShell => {
                        if is_local {
                            if let Some(primary) = self.tabs[tab_idx].selected_local_path.as_deref()
                            {
                                reveal_local_path_in_os(primary);
                            }
                        }
                    }
                },
                NativePaneEvent::FilesDropped {
                    target_is_local,
                    source_paths,
                    target_dir_override,
                } => {
                    if target_is_local {
                        let dest_dir = target_dir_override
                            .unwrap_or_else(|| self.tabs[tab_idx].local_path.clone());
                        let entries = resolve_remote_drop_sources(
                            &self.tabs[tab_idx].remote_entries,
                            &source_paths,
                        );
                        for entry in entries {
                            self.enqueue_file_transfer_to_dir(
                                tab_idx, false, &entry, &dest_dir, cx,
                            );
                        }
                    } else {
                        let dest_dir = target_dir_override
                            .unwrap_or_else(|| self.tabs[tab_idx].remote_path.clone());
                        let entries = resolve_local_drop_sources(
                            &self.tabs[tab_idx].local_entries,
                            &source_paths,
                        );
                        for entry in entries {
                            self.enqueue_file_transfer_to_dir(tab_idx, true, &entry, &dest_dir, cx);
                        }
                    }
                }
            }
        }
    }

    /// Generates remote URLs for the current remote selection, writes them to the clipboard,
    /// and updates the tab status message without overwriting the clipboard on empty or error results.
    pub fn copy_selected_remote_urls(
        &mut self,
        tab_idx: usize,
        kind: RemoteUrlKind,
        cx: &mut Context<Self>,
    ) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let selected = self.selected_entries(tab_idx, false);
        let Some(backend) = self.tabs[tab_idx].remote_backend.clone() else {
            return;
        };
        if selected.is_empty() {
            return;
        }
        let t = i18n();
        match collect_remote_item_urls(backend.as_ref(), &selected, kind) {
            Ok(urls) if !urls.is_empty() => {
                cx.write_to_clipboard(ClipboardItem::new_string(urls.join("\n")));
                self.tabs[tab_idx].status_message = Some(t.msg_copied_remote_url(urls.len(), kind));
            }
            Ok(_) => {
                self.tabs[tab_idx].status_message = Some(t.msg_copy_url_unavailable());
            }
            Err(e) => {
                let clean = format_single_line_status(&e.to_string());
                self.tabs[tab_idx].status_message = Some(t.msg_copy_url_failed(&clean));
            }
        }
        cx.notify();
    }

    fn render_custom_title_bar(
        &self,
        active_idx: usize,
        active_transfer_count: usize,
        total_transfers: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = i18n();
        let close_tip = t.close_tab_tooltip();
        let tab_items: Vec<Tab> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(idx, tab)| {
                let proto_icon = protocol_icon_element(tab.form.protocol, PROTOCOL_ICON_XS);
                let dot_color = if tab.is_connected {
                    if tab.is_reconnecting_remote {
                        accent_amber()
                    } else if tab.remote_error_banner.is_some() {
                        accent_red()
                    } else {
                        accent_green()
                    }
                } else if tab.is_connecting() {
                    accent_amber()
                } else {
                    text_muted()
                };

                Tab::new()
                    .prefix(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(div().size(px(6.0)).rounded(px(99.0)).bg(dot_color))
                            .child(proto_icon),
                    )
                    .label(tab.title.clone())
                    .suffix(
                        div()
                            .id(("close-tab-stop", idx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                Button::new(("close-tab", idx))
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .icon(IconName::X)
                                    .tooltip(close_tip)
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        this.close_tab(idx, window, cx);
                                    })),
                            ),
                    )
            })
            .collect();

        let tab_bar = TabBar::new("workspace-titlebar-tabs")
            .folder()
            .small()
            .selected_index(active_idx)
            .on_click(cx.listener(|this, &ix, _window, cx| {
                this.active_tab = ix;
                cx.notify();
            }))
            .children(tab_items)
            .suffix(
                div().pl_1().flex().items_center().child(
                    Button::new("new-tab-btn")
                        .xsmall()
                        .ghost()
                        .compact()
                        .icon(IconName::Plus)
                        .tooltip(t.new_tab_tooltip())
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.add_tab(window, cx);
                        })),
                ),
            );

        let left_brand_and_tabs = h_flex()
            .h_full()
            .gap_2()
            .items_center()
            .overflow_hidden()
            .child(
                h_flex()
                    .gap_1p5()
                    .px_2()
                    .py_0p5()
                    .rounded(px(6.0))
                    .bg(bg_elevated())
                    .items_center()
                    .child(img("icons/brand_logo.png").size(px(16.0)))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child("Rustduck"),
                    ),
            )
            .child(
                div()
                    .id("titlebar-tab-strip-interactive")
                    .h_full()
                    .flex()
                    .items_end()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(tab_bar),
            );

        let right_actions = h_flex()
            .id("titlebar-right-actions")
            .pr_2()
            .gap_1p5()
            .items_center()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when_some(self.tabs[active_idx].status_message.clone(), |el, msg| {
                let single_line = format_single_line_status(&msg);
                let is_err = is_error_status_message(&single_line);
                el.child(
                    h_flex()
                        .max_w(px(420.0))
                        .px_2p5()
                        .py_0p5()
                        .rounded(px(99.0))
                        .bg(bg_elevated())
                        .border_1()
                        .border_color(if is_err {
                            accent_red()
                        } else {
                            border_subtle()
                        })
                        .overflow_hidden()
                        .items_center()
                        .child(
                            div()
                                .max_w(px(396.0))
                                .truncate()
                                .text_xs()
                                .text_color(if is_err { accent_red() } else { accent_blue() })
                                .child(single_line),
                        ),
                )
            })
            .when_some(
                match &self.update_install {
                    UpdateInstallState::Downloading {
                        version,
                        downloaded,
                        total,
                        ..
                    } => {
                        let pct = progress_percent(*downloaded, *total);
                        Some((
                            "top-update-downloading-btn",
                            IconName::Download,
                            t.titlebar_update_downloading_label(pct),
                            t.about_update_downloading(version, pct),
                            false,
                            false,
                        ))
                    }
                    UpdateInstallState::ReadyToInstall { version, .. } => Some((
                        "top-update-ready-btn",
                        IconName::RefreshCw,
                        t.titlebar_update_ready_label(version),
                        t.update_modal_ready_title(version),
                        true,
                        false,
                    )),
                    UpdateInstallState::Failed { .. } => Some((
                        "top-update-failed-btn",
                        IconName::Info,
                        t.titlebar_update_failed_label().to_string(),
                        t.titlebar_update_failed_tooltip().to_string(),
                        false,
                        true,
                    )),
                    UpdateInstallState::Installing { .. } => None,
                    UpdateInstallState::Idle => match &self.update_state {
                        UpdateCheckState::UpdateAvailable {
                            update,
                            skipped: false,
                        } => {
                            let tooltip = if update.can_self_apply {
                                t.titlebar_update_badge_tooltip_self_apply(&update.version)
                            } else {
                                t.titlebar_update_badge_tooltip(&update.version)
                            };
                            Some((
                                "top-update-available-btn",
                                IconName::Download,
                                t.titlebar_update_badge_label(&update.version),
                                tooltip,
                                true,
                                false,
                            ))
                        }
                        _ => None,
                    },
                },
                |el, (id, icon, label, tooltip, is_primary, is_danger)| {
                    let btn = Button::new(id)
                        .xsmall()
                        .icon(icon)
                        .label(label)
                        .tooltip(tooltip)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.open_update_modal(cx);
                        }));
                    let styled_btn = if is_danger {
                        btn.danger()
                    } else if is_primary {
                        btn.primary()
                    } else {
                        btn.secondary()
                    };
                    el.child(styled_btn)
                },
            )
            .child(
                Button::new("top-open-settings")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Settings)
                    .label(t.settings_button_label())
                    .tooltip(t.settings_button_tooltip())
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        if this.settings_open {
                            this.settings_open = false;
                        } else {
                            if matches!(this.update_install, UpdateInstallState::Installing { .. })
                            {
                                return;
                            }
                            if this.update_modal_open {
                                this.close_update_modal(cx);
                            }
                            this.settings_open = true;
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("top-toggle-transfers")
                    .xsmall()
                    .secondary()
                    .icon(IconName::ArrowUpDown)
                    .label(t.transfers_button_label(active_transfer_count, total_transfers))
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.drawer_expanded = !this.drawer_expanded;
                        cx.notify();
                    })),
            );

        TitleBar::new()
            .child(left_brand_and_tabs)
            .child(right_actions)
            .into_any_element()
    }
}

/// Collects non-empty remote URLs for `entries` in selection order using `backend.build_item_url`.
pub fn collect_remote_item_urls(
    backend: &dyn StorageBackend,
    entries: &[FileEntry],
    kind: RemoteUrlKind,
) -> anyhow::Result<Vec<String>> {
    let mut urls = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(url) = backend.build_item_url(entry, kind)? {
            urls.push(url);
        }
    }
    Ok(urls)
}

pub fn format_single_line_status(msg: &str) -> String {
    msg.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn is_error_status_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("失败")
        || msg.contains("无效")
        || msg.contains("错误")
        || msg.contains("异常")
        || msg.contains("缺少")
        || msg.contains("未检测到")
        || msg.contains("不能")
        || lower.contains("failed")
        || lower.contains("invalid")
        || lower.contains("error")
        || lower.contains("missing")
        || lower.contains("cannot")
        || lower.contains("secret not found")
}

fn reveal_local_path_in_os(path: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{path}"))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

/// Returns `true` when OS-native file list child windows must be hidden so GPUI chrome or modals
/// are never occluded by Win32 `SysListView32` / AppKit `NSTableView`.
pub fn should_hide_native_file_lists(
    is_connected: bool,
    settings_open: bool,
    has_action_modal: bool,
    update_modal_open: bool,
) -> bool {
    !is_connected || settings_open || has_action_modal || update_modal_open
}

/// Returns `true` when pressing `Escape` in GPUI chrome should cancel an in-flight pane listing.
pub fn can_cancel_pane_listing_on_escape(
    is_connected: bool,
    settings_open: bool,
    has_action_modal: bool,
    update_modal_open: bool,
) -> bool {
    is_connected && !settings_open && !has_action_modal && !update_modal_open
}

impl Render for RustduckWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_idx = self.active_tab.min(self.tabs.len().saturating_sub(1));
        let is_connected = self.tabs[active_idx].is_connected;
        let has_action_modal = self.tabs[active_idx].has_action_modal();
        if should_hide_native_file_lists(
            is_connected,
            self.settings_open,
            has_action_modal,
            self.update_modal_open,
        ) {
            self.native_file_list_host.hide_all();
        } else {
            self.tabs[active_idx].sync_visible_caches_if_needed(cx);
        }
        if self.update_modal_open && !self.update_modal_focus.contains_focused(window, cx) {
            window.focus(&self.update_modal_focus, cx);
        }
        let desired_title = format!("Rustduck — {}", self.tabs[active_idx].title);
        if self.last_window_title != desired_title {
            window.set_window_title(&desired_title);
            self.last_window_title = desired_title;
        }

        let transfer_tasks = self.transfer_manager.snapshot();
        let active_transfer_count = count_active_transfers(&transfer_tasks);

        let title_bar_el = self.render_custom_title_bar(
            active_idx,
            active_transfer_count,
            transfer_tasks.len(),
            cx,
        );
        let body_el = if is_connected {
            render_dual_pane_view(active_idx, self, cx)
        } else {
            render_new_tab_view(active_idx, self, cx)
        };
        let drawer_el = render_transfer_drawer(&transfer_tasks, self.drawer_expanded, cx);
        let action_modal_el = is_connected
            .then(|| render_pane_action_modal(active_idx, self, cx))
            .flatten();
        let settings_modal_el = self.settings_open.then(|| render_settings_modal(self, cx));
        let update_modal_el = self
            .update_modal_open
            .then(|| render_update_modal(self, active_transfer_count, cx));

        let can_cancel_listing = can_cancel_pane_listing_on_escape(
            is_connected,
            self.settings_open,
            has_action_modal,
            self.update_modal_open,
        );

        v_flex()
            .relative()
            .size_full()
            .bg(bg_canvas())
            .text_color(text_primary())
            .when(self.update_modal_open, |root| {
                root.on_key_down(cx.listener(|ws, ev: &gpui_kit::KeyDownEvent, _window, cx| {
                    if ev.keystroke.key != "escape" || ev.keystroke.modifiers.modified() {
                        return;
                    }
                    ws.close_update_modal(cx);
                    cx.stop_propagation();
                }))
            })
            // Esc while focus is in the GPUI chrome (breadcrumbs, header) —
            // the native lists report their own Esc via CancelPending.
            .when(can_cancel_listing, |root| {
                root.on_key_down(cx.listener(move |ws, ev: &gpui_kit::KeyDownEvent, window, cx| {
                    if ev.keystroke.key != "escape" || ev.keystroke.modifiers.modified() {
                        return;
                    }
                    let Some(tab) = ws.tabs.get(active_idx) else {
                        return;
                    };
                    let panes: Vec<bool> = [false, true]
                        .into_iter()
                        .filter(|&is_local| tab.has_cancellable_pending_op(is_local))
                        .collect();
                    if panes.is_empty() {
                        return;
                    }
                    for is_local in panes {
                        ws.cancel_pane_pending_op(active_idx, is_local, window, cx);
                    }
                    cx.stop_propagation();
                }))
            })
            .child(title_bar_el)
            .child(div().flex_1().w_full().overflow_hidden().child(body_el))
            .child(drawer_el)
            .when_some(action_modal_el, |el, modal| el.child(modal))
            .when_some(settings_modal_el, |el, modal| el.child(modal))
            .when_some(update_modal_el, |el, modal| el.child(modal))
    }
}

impl Drop for RustduckWorkspace {
    fn drop(&mut self) {
        self.release_all_resources();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Bounds, Point, px, size};

    #[test]
    fn test_workspace_window_options_sets_taskbar_title_and_custom_titlebar() {
        let bounds = Bounds::new(Point::default(), size(px(1280.0), px(800.0)));
        let opts = workspace_window_options(bounds);
        let tb = opts.titlebar.expect("titlebar options must be present");
        assert_eq!(tb.title.as_deref(), Some("Rustduck"));
        assert!(tb.appears_transparent);
    }

    #[test]
    fn test_form_field_values_from_bookmark_and_blank_reset_clears_all_credentials_and_fields() {
        let bm_s3 = Bookmark {
            id: Uuid::new_v4(),
            name: "Prod OSS".into(),
            config: ProtocolConfig::S3(S3Config {
                preset: S3Preset::AlibabaOss,
                endpoint: "https://oss-cn-shanghai.aliyuncs.com".into(),
                region: "cn-shanghai".into(),
                access_key_id: "LTAI_PROD_KEY".into(),
                bucket: Some("prod-bucket".into()),
                initial_prefix: "/assets".into(),
                addressing_style: S3AddressingStyle::VirtualHosted,
                ..S3Config::default()
            }),
        };

        let loaded = FormFieldValues::from_bookmark(&bm_s3, "TOP_SECRET_KEY_123");
        assert_eq!(loaded.bookmark_id, Some(bm_s3.id));
        assert_eq!(loaded.name, "Prod OSS");
        assert_eq!(loaded.secret, "TOP_SECRET_KEY_123");
        assert_eq!(loaded.s3_access_key, "LTAI_PROD_KEY");
        assert_eq!(loaded.s3_bucket, "prod-bucket");
        assert_eq!(loaded.initial_path, "/assets");

        let reset = FormFieldValues::blank_for_protocol(loaded.protocol);
        assert_eq!(reset.bookmark_id, None);
        assert!(reset.name.is_empty());
        assert!(reset.secret.is_empty());
        assert!(reset.s3_access_key.is_empty());
        assert!(reset.s3_bucket.is_empty());
        assert!(reset.sftp_host.is_empty());
        assert!(reset.ftp_host.is_empty());
        assert!(reset.smb_server.is_empty());
        assert!(reset.webdav_endpoint.is_empty());
        assert_eq!(reset.conn_proxy_mode, ConnectionProxyMode::Default);
        assert!(reset.conn_proxy_url.is_empty());
        assert_eq!(reset.initial_path, "/");
    }

    #[test]
    fn test_form_field_values_to_protocol_config_all_protocols() {
        let mut sftp_vals = FormFieldValues::blank_for_protocol(ProtocolKind::Sftp);
        sftp_vals.sftp_host = "10.0.0.12".into();
        sftp_vals.conn_proxy_mode = ConnectionProxyMode::Custom;
        sftp_vals.conn_proxy_url = "socks5://127.0.0.1:1080".into();
        match sftp_vals.to_protocol_config() {
            ProtocolConfig::Sftp(c) => {
                assert_eq!(c.proxy_mode, ConnectionProxyMode::Custom);
                assert_eq!(c.proxy_url.as_deref(), Some("socks5://127.0.0.1:1080"));
            }
            _ => panic!("expected SFTP config"),
        }

        let mut ftp_vals = FormFieldValues::blank_for_protocol(ProtocolKind::Ftp);
        ftp_vals.ftp_host = "ftp.example.com".into();
        ftp_vals.ftp_port = "2121".into();
        ftp_vals.ftp_user = "deploy".into();
        ftp_vals.ftp_use_tls = true;
        ftp_vals.initial_path = "/pub".into();
        ftp_vals.conn_proxy_mode = ConnectionProxyMode::Direct;
        ftp_vals.conn_proxy_url = "http://ignored:7890".into();
        match ftp_vals.to_protocol_config() {
            ProtocolConfig::Ftp(c) => {
                assert_eq!(c.host, "ftp.example.com");
                assert_eq!(c.port, 2121);
                assert_eq!(c.username, "deploy");
                assert!(c.use_tls);
                assert_eq!(c.initial_path, "/pub");
                assert_eq!(c.proxy_mode, ConnectionProxyMode::Direct);
                assert_eq!(c.proxy_url, None);
            }
            _ => panic!("expected FTP config"),
        }

        let mut dav_vals = FormFieldValues::blank_for_protocol(ProtocolKind::WebDav);
        dav_vals.webdav_endpoint = "https://dav.example.com/remote.php/dav".into();
        dav_vals.webdav_user = "alice".into();
        dav_vals.initial_path = "/notes".into();
        dav_vals.conn_proxy_mode = ConnectionProxyMode::Custom;
        dav_vals.conn_proxy_url = "http://127.0.0.1:7890".into();
        match dav_vals.to_protocol_config() {
            ProtocolConfig::WebDav(c) => {
                assert_eq!(c.endpoint, "https://dav.example.com/remote.php/dav");
                assert_eq!(c.username, "alice");
                assert_eq!(c.initial_path, "/notes");
                assert_eq!(c.proxy_mode, ConnectionProxyMode::Custom);
                assert_eq!(c.proxy_url.as_deref(), Some("http://127.0.0.1:7890"));
            }
            _ => panic!("expected WebDAV config"),
        }

        let mut gdrive_vals = FormFieldValues::blank_for_protocol(ProtocolKind::GoogleDrive);
        gdrive_vals.gdrive_client_id = "my-cid".into();
        gdrive_vals.gdrive_client_secret = "my-csec".into();
        gdrive_vals.conn_proxy_mode = ConnectionProxyMode::Custom;
        gdrive_vals.conn_proxy_url = "socks5://127.0.0.1:1080".into();
        match gdrive_vals.to_protocol_config() {
            ProtocolConfig::GoogleDrive(c) => {
                assert_eq!(c.client_id, "my-cid");
                assert_eq!(c.client_secret.as_deref(), Some("my-csec"));
                assert_eq!(c.proxy_mode, ConnectionProxyMode::Custom);
                assert_eq!(c.proxy_url.as_deref(), Some("socks5://127.0.0.1:1080"));
            }
            _ => panic!("expected GoogleDrive config"),
        }

        // Legacy GoogleDrive bookmark (proxy_mode = Default + non-empty proxy_url) upgrades to Custom in form
        let legacy_gdrive_bm = Bookmark {
            id: Uuid::new_v4(),
            name: "Legacy GDrive".into(),
            config: ProtocolConfig::GoogleDrive(GoogleDriveConfig {
                client_id: "legacy-cid".into(),
                client_secret: None,
                proxy_mode: ConnectionProxyMode::Default,
                proxy_url: Some("http://127.0.0.1:7890".into()),
                initial_path: "/".into(),
            }),
        };
        let legacy_loaded = FormFieldValues::from_bookmark(&legacy_gdrive_bm, "rt");
        assert_eq!(legacy_loaded.conn_proxy_mode, ConnectionProxyMode::Custom);
        assert_eq!(legacy_loaded.conn_proxy_url, "http://127.0.0.1:7890");

        let mut od_vals = FormFieldValues::blank_for_protocol(ProtocolKind::OneDrive);
        od_vals.onedrive_client_id = "od-cid".into();
        od_vals.onedrive_client_secret = "od-csec".into();
        od_vals.conn_proxy_mode = ConnectionProxyMode::Custom;
        od_vals.conn_proxy_url = "http://127.0.0.1:7890".into();
        match od_vals.to_protocol_config() {
            ProtocolConfig::OneDrive(c) => {
                assert_eq!(c.client_id, "od-cid");
                assert_eq!(c.client_secret.as_deref(), Some("od-csec"));
                assert_eq!(c.proxy_mode, ConnectionProxyMode::Custom);
                assert_eq!(c.proxy_url.as_deref(), Some("http://127.0.0.1:7890"));
            }
            _ => panic!("expected OneDrive config"),
        }

        let od_bm = Bookmark {
            id: Uuid::new_v4(),
            name: "Work OneDrive".into(),
            config: od_vals.to_protocol_config(),
        };
        let od_from_bm = FormFieldValues::from_bookmark(&od_bm, "rt-token");
        assert_eq!(od_from_bm.onedrive_client_id, "od-cid");
        assert_eq!(od_from_bm.onedrive_client_secret, "od-csec");
        assert_eq!(od_from_bm.conn_proxy_mode, ConnectionProxyMode::Custom);
        assert_eq!(od_from_bm.conn_proxy_url, "http://127.0.0.1:7890");
        let od_blank = FormFieldValues::blank_for_protocol(ProtocolKind::OneDrive);
        assert!(od_blank.onedrive_client_id.is_empty());
        assert!(od_blank.onedrive_client_secret.is_empty());
        assert_eq!(od_blank.conn_proxy_mode, ConnectionProxyMode::Default);
        assert!(od_blank.conn_proxy_url.is_empty());
    }

    #[tokio::test]
    async fn test_pane_listing_drop_aborts_inflight_list_task() {
        let (tx, rx) = futures::channel::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let _ = tx.send(());
        });
        let mut slot = Some(PaneListing {
            generation: 1,
            target_path: "/slow".to_string(),
            started_at: std::time::Instant::now(),
            revealed: false,
            abort_handle: handle.abort_handle(),
        });
        // Cancelling (taking + dropping the listing) must abort the request so
        // the result channel closes instead of delivering a stale listing.
        drop(slot.take());
        assert!(handle.await.unwrap_err().is_cancelled());
        assert!(rx.await.is_err());
    }

    #[tokio::test]
    async fn test_tab_connect_attempt_tracker_cancels_aborts_and_ignores_stale_completions() {
        let mut tracker = TabConnectAttemptTracker::default();
        assert!(!tracker.is_connecting());
        assert_eq!(tracker.pending_op(), None);

        // 1. Start a Connect attempt and attach an abortable background task
        let (id1, cancel1) = tracker.begin(PendingConnOp::Connect);
        assert!(tracker.is_connecting());
        assert_eq!(tracker.pending_op(), Some(PendingConnOp::Connect));
        assert!(!cancel1.is_cancelled());

        let spawned1 = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        tracker.attach_abort_handle(id1, spawned1.abort_handle());

        // 2. User cancels the hung connection attempt
        let cancelled_op = tracker.cancel_current();
        assert_eq!(cancelled_op, Some(PendingConnOp::Connect));
        assert!(!tracker.is_connecting());
        assert_eq!(tracker.pending_op(), None);
        assert!(cancel1.is_cancelled());
        assert!(!tracker.finish_if_current(id1));
        let join1 = spawned1.await;
        assert!(join1.unwrap_err().is_cancelled());

        // 3. Start OAuth attempt, then user clicks Retry / switches bookmark -> supersedes id2
        let (id2, cancel2) = tracker.begin(PendingConnOp::OAuth);
        assert_ne!(id2, id1);
        assert_eq!(tracker.pending_op(), Some(PendingConnOp::OAuth));

        let (id3, cancel3) = tracker.begin(PendingConnOp::Test);
        assert!(cancel2.is_cancelled());
        assert!(!cancel3.is_cancelled());
        assert_eq!(tracker.pending_op(), Some(PendingConnOp::Test));
        assert!(!tracker.finish_if_current(id2));
        assert!(tracker.finish_if_current(id3));
        assert!(!tracker.is_connecting());

        // 4. Dropping tracker (e.g. closing tab) cancels and aborts in-flight task automatically
        let spawned_drop = {
            let mut drop_tracker = TabConnectAttemptTracker::default();
            let (id_drop, cancel_drop) = drop_tracker.begin(PendingConnOp::OAuth);
            let task = tokio::spawn(async move {
                cancel_drop.cancelled().await;
            });
            drop_tracker.attach_abort_handle(id_drop, task.abort_handle());
            task
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), spawned_drop)
            .await
            .expect("dropping TabConnectAttemptTracker must immediately unblock/abort task");
    }

    #[test]
    fn test_build_protocol_config_from_values_handles_single_bucket_and_empty_bucket() {
        let cfg = build_protocol_config_from_values(
            ProtocolKind::S3,
            "",
            "22",
            "root",
            "",
            S3Preset::TencentCos,
            "https://cos.ap-shanghai.myqcloud.com",
            "ap-shanghai",
            "AKID123",
            "  ",
            S3AddressingStyle::VirtualHosted,
            "",
            "445",
            "",
            "",
            "",
            "/releases",
        );

        match cfg {
            ProtocolConfig::S3(s3) => {
                assert_eq!(s3.bucket, None);
                assert_eq!(s3.endpoint, "https://cos.ap-shanghai.myqcloud.com");
                assert_eq!(s3.region, "ap-shanghai");
            }
            _ => panic!("expected S3 config"),
        }
    }

    #[test]
    fn test_detect_newly_completed_transfers_and_smb_port_domain_config() {
        let smb_cfg = build_protocol_config_from_values(
            ProtocolKind::Smb,
            "",
            "22",
            "root",
            "",
            S3Preset::Custom,
            "",
            "",
            "",
            "",
            S3AddressingStyle::PathStyle,
            "10.0.0.8",
            "1445",
            "engineering",
            "alice",
            "CORP",
            "/docs",
        );

        match smb_cfg {
            ProtocolConfig::Smb(smb) => {
                assert_eq!(smb.server, "10.0.0.8");
                assert_eq!(smb.port, 1445);
                assert_eq!(smb.share, "engineering");
                assert_eq!(smb.username, "alice");
                assert_eq!(smb.domain.as_deref(), Some("CORP"));
            }
            _ => panic!("expected SMB config"),
        }

        let mut seen = HashSet::new();
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let tasks = vec![
            TransferTask {
                id: id1,
                file_name: "a.txt".to_string(),
                source_path: "/a.txt".to_string(),
                dest_path: "/b.txt".to_string(),
                direction: TransferDirection::Upload,
                total_bytes: 100,
                transferred_bytes: 100,
                speed_bytes_per_sec: 0,
                status: TransferStatus::Completed,
                can_pause_resume: true,
            },
            TransferTask {
                id: id2,
                file_name: "c.txt".to_string(),
                source_path: "/c.txt".to_string(),
                dest_path: "/d.txt".to_string(),
                direction: TransferDirection::Download,
                total_bytes: 100,
                transferred_bytes: 50,
                speed_bytes_per_sec: 10,
                status: TransferStatus::InProgress,
                can_pause_resume: true,
            },
        ];

        let (active, up_done, down_done) = detect_newly_completed_transfers(&mut seen, &tasks);
        assert!(active);
        assert!(up_done);
        assert!(!down_done);

        let (active2, up_done2, down_done2) = detect_newly_completed_transfers(&mut seen, &tasks);
        assert!(active2);
        assert!(!up_done2);
        assert!(!down_done2);
    }

    #[test]
    fn test_detect_transfer_watcher_updates_wakes_on_failed_and_cancelled_and_prunes_stale_ids() {
        let mut seen_completed = HashSet::new();
        let mut seen_terminal = HashSet::new();
        let id_cancel = Uuid::new_v4();
        let id_fail = Uuid::new_v4();
        let id_done = Uuid::new_v4();

        let make_task = |id: Uuid, dir: TransferDirection, status: TransferStatus| TransferTask {
            id,
            file_name: "promise.bin".to_string(),
            source_path: "/promise.bin".to_string(),
            dest_path: "Finder".to_string(),
            direction: dir,
            total_bytes: 100,
            transferred_bytes: 50,
            speed_bytes_per_sec: 10,
            status,
            can_pause_resume: false,
        };

        // 1. Both active -> has_active = true, no completions, no terminal transitions
        let tasks_active = vec![
            make_task(id_cancel, TransferDirection::Download, TransferStatus::InProgress),
            make_task(id_fail, TransferDirection::Upload, TransferStatus::InProgress),
        ];
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_active
            ),
            (true, false, false, false)
        );

        // 2. First task transitions InProgress -> Cancelled while second stays InProgress
        let tasks_one_cancelled = vec![
            make_task(id_cancel, TransferDirection::Download, TransferStatus::Cancelled),
            make_task(id_fail, TransferDirection::Upload, TransferStatus::InProgress),
        ];
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_one_cancelled
            ),
            (true, false, false, true)
        );

        // 3. Subsequent poll with same state must NOT re-trigger terminal_changed
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_one_cancelled
            ),
            (true, false, false, false)
        );

        // 4. Second task transitions InProgress -> Failed(_) with no active tasks left
        let tasks_both_terminal = vec![
            make_task(id_cancel, TransferDirection::Download, TransferStatus::Cancelled),
            make_task(
                id_fail,
                TransferDirection::Upload,
                TransferStatus::Failed("broken pipe".into()),
            ),
        ];
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_both_terminal
            ),
            (false, false, false, true)
        );

        // 5. Subsequent poll stays quiet (no active, no completions, no new terminal transitions)
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_both_terminal
            ),
            (false, false, false, false)
        );

        // 6. Retrying a failed task prunes its terminal ID so a second failure triggers again
        let tasks_retry = vec![
            make_task(id_cancel, TransferDirection::Download, TransferStatus::Cancelled),
            make_task(id_fail, TransferDirection::Upload, TransferStatus::Queued),
        ];
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_retry
            ),
            (true, false, false, false)
        );
        assert!(!seen_terminal.contains(&id_fail));
        assert!(seen_terminal.contains(&id_cancel));

        let tasks_retry_fail = vec![
            make_task(id_cancel, TransferDirection::Download, TransferStatus::Cancelled),
            make_task(
                id_fail,
                TransferDirection::Upload,
                TransferStatus::Failed("timeout".into()),
            ),
            make_task(id_done, TransferDirection::Download, TransferStatus::Completed),
        ];
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_retry_fail
            ),
            (false, false, true, true)
        );
        assert!(seen_completed.contains(&id_done));

        // 7. Clearing completed/cancelled tasks prunes stale IDs from both tracking sets
        let tasks_after_clear = vec![make_task(
            id_fail,
            TransferDirection::Upload,
            TransferStatus::Failed("timeout".into()),
        )];
        assert_eq!(
            detect_transfer_watcher_updates(
                &mut seen_completed,
                &mut seen_terminal,
                &tasks_after_clear
            ),
            (false, false, false, false)
        );
        assert!(!seen_completed.contains(&id_done));
        assert!(!seen_terminal.contains(&id_cancel));
        assert!(seen_terminal.contains(&id_fail));
    }

    #[test]
    fn test_pane_visible_cache_rebuilds_only_on_change_and_bumps_revision() {
        let entries = vec![
            FileEntry {
                name: "b.txt".into(),
                path: "/b.txt".into(),
                kind: FileKind::File,
                size: 10,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: ".secret".into(),
                path: "/.secret".into(),
                kind: FileKind::File,
                size: 5,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "a.txt".into(),
                path: "/a.txt".into(),
                kind: FileKind::File,
                size: 20,
                modified_unix: None,
                permissions: None,
            },
        ];

        let mut cache = PaneVisibleCache::new();
        cache.force_rebuild(&entries, "", false, SortColumn::Name, true, true, "..");
        assert_eq!(cache.revision, 1);
        assert_eq!(cache.rows.len(), 3);
        assert!(cache.rows[0].is_parent_row);
        assert_eq!(cache.rows[1].name, "a.txt");
        assert_eq!(cache.rows[2].name, "b.txt");
        assert_eq!(cache.summary, (0, 2, 30));

        let rebuilt = cache.sync_if_needed(&entries, "", false, SortColumn::Name, true, true, "..");
        assert!(!rebuilt);
        assert_eq!(cache.revision, 1);

        let rebuilt2 =
            cache.sync_if_needed(&entries, "b", false, SortColumn::Name, true, true, "..");
        assert!(rebuilt2);
        assert_eq!(cache.revision, 2);
        assert_eq!(cache.rows.len(), 2);
        assert_eq!(cache.rows[1].name, "b.txt");
    }

    #[test]
    fn test_multi_selection_state_syncs_primary_and_prunes_stale_entries() {
        let mut selected_paths = Vec::new();
        let mut primary_path = None;

        sync_pane_selection(
            &mut selected_paths,
            &mut primary_path,
            vec!["/a.txt".to_string(), "/b.txt".to_string()],
        );
        assert_eq!(selected_paths, vec!["/a.txt", "/b.txt"]);
        assert_eq!(primary_path.as_deref(), Some("/a.txt"));

        let refreshed = vec![
            FileEntry {
                name: "b.txt".into(),
                path: "/b.txt".into(),
                kind: FileKind::File,
                size: 20,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "c.txt".into(),
                path: "/c.txt".into(),
                kind: FileKind::File,
                size: 30,
                modified_unix: None,
                permissions: None,
            },
        ];
        prune_selection_against_entries(&mut selected_paths, &mut primary_path, &refreshed);
        assert_eq!(selected_paths, vec!["/b.txt"]);
        assert_eq!(primary_path.as_deref(), Some("/b.txt"));

        sync_pane_selection(&mut selected_paths, &mut primary_path, Vec::new());
        assert!(selected_paths.is_empty());
        assert_eq!(primary_path, None);
    }

    #[test]
    fn test_resolve_drop_sources_handles_external_local_files_and_remote_entries() {
        let tmp_dir = std::env::temp_dir().join(format!("rustduck_drop_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let ext_file = tmp_dir.join("external_finder_drop.bin");
        std::fs::write(&ext_file, b"hello-native-drag-drop").unwrap();

        let ext_path_str = ext_file.to_string_lossy().to_string();
        let resolved_local = resolve_local_drop_sources(&[], std::slice::from_ref(&ext_path_str));
        assert_eq!(resolved_local.len(), 1);
        assert_eq!(resolved_local[0].name, "external_finder_drop.bin");
        assert_eq!(resolved_local[0].kind, FileKind::File);
        assert_eq!(resolved_local[0].size, 22);

        let _ = std::fs::remove_dir_all(&tmp_dir);

        let remote_entries = vec![
            FileEntry {
                name: "my-bucket".into(),
                path: "/my-bucket".into(),
                kind: FileKind::Bucket,
                size: 0,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "archive.tar.gz".into(),
                path: "/my-bucket/archive.tar.gz".into(),
                kind: FileKind::File,
                size: 4096,
                modified_unix: None,
                permissions: None,
            },
        ];
        let resolved_remote = resolve_remote_drop_sources(
            &remote_entries,
            &[
                "/my-bucket".to_string(),
                "/my-bucket/archive.tar.gz".to_string(),
            ],
        );
        assert_eq!(resolved_remote.len(), 1);
        assert_eq!(resolved_remote[0].name, "archive.tar.gz");
    }

    #[test]
    fn test_format_single_line_status_and_error_classification() {
        let multiline =
            "Connection failed:\n\tSignatureDoesNotMatch   \n  The Signature is invalid.";
        let clean = format_single_line_status(multiline);
        assert_eq!(
            clean,
            "Connection failed: SignatureDoesNotMatch The Signature is invalid."
        );
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\t'));

        assert!(is_error_status_message("连接失败: S3 签名错误"));
        assert!(is_error_status_message("Connection failed: 403 Forbidden"));
        assert!(is_error_status_message("连接参数无效: 请填写 SecretKey"));
        assert!(is_error_status_message(
            "Invalid connection config: missing SecretKey"
        ));
        assert!(!is_error_status_message("已载入收藏配置「ace-cdn-na」"));
        assert!(!is_error_status_message("Loaded favorite \"ace-cdn-na\""));
    }

    #[test]
    fn test_ensure_valid_local_dir_or_fallback_recovers_from_deleted_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let valid_dir = tmp.path().join("my_folder");
        std::fs::create_dir_all(&valid_dir).unwrap();
        let valid_str = valid_dir.to_string_lossy().to_string();

        let (resolved, fell_back) = ensure_valid_local_dir_or_fallback(&valid_str);
        assert!(!fell_back);
        assert_eq!(resolved, valid_str);

        std::fs::remove_dir_all(&valid_dir).unwrap();
        let (fallback_path, fell_back_after_delete) =
            ensure_valid_local_dir_or_fallback(&valid_str);
        assert!(fell_back_after_delete);
        assert_ne!(fallback_path, valid_str);
        assert!(
            std::fs::metadata(&fallback_path)
                .map(|m| m.is_dir())
                .unwrap_or(false)
        );
    }

    #[test]
    fn test_quit_mode_and_main_window_close_policy_exits_cleanly_on_macos() {
        // On macOS, gpui::QuitMode::Default leaves the app running in the Dock with no window.
        // Rustduck must explicitly use QuitMode::LastWindowClosed across all platforms.
        assert_eq!(preferred_app_quit_mode(), gpui_kit::QuitMode::LastWindowClosed);

        // Closing the main window must always trigger process exit, even if an auxiliary window exists.
        assert!(should_quit_after_window_closed(true, 1));
        assert!(should_quit_after_window_closed(true, 0));
        // Closing the last remaining window must also trigger process exit.
        assert!(should_quit_after_window_closed(false, 0));
        // Closing a non-main auxiliary window while the main window remains open must not quit.
        assert!(!should_quit_after_window_closed(false, 1));

        // Verify macOS menu bar & Cmd+Q keybinding construct cleanly without runtime parse panics.
        let _kb = macos_quit_keybinding();
        let menus = build_macos_app_menus();
        assert_eq!(menus.len(), 1);
        assert_eq!(menus[0].name.as_ref(), "Rustduck");
        assert_eq!(
            menus[0].items.len(),
            3,
            "Rustduck macOS app menu must contain Check for Updates, Separator, and Quit Rustduck"
        );
        match &menus[0].items[0] {
            gpui_kit::MenuItem::Action { name, action, .. } => {
                assert_eq!(name.as_ref(), i18n().menu_check_for_updates());
                assert!(action.partial_eq(&CheckForUpdates));
            }
            _ => panic!("first macOS app menu item must be the Check for Updates action"),
        }
        assert!(
            matches!(menus[0].items[1], gpui_kit::MenuItem::Separator),
            "second macOS app menu item must be a separator"
        );
        match &menus[0].items[2] {
            gpui_kit::MenuItem::Action { name, action, .. } => {
                assert_eq!(name.as_ref(), "Quit Rustduck");
                assert!(action.partial_eq(&QuitApp));
            }
            _ => panic!("third macOS app menu item must be the Quit Rustduck action"),
        }

        let main_src = include_str!("../main.rs");
        assert!(
            main_src.contains("preferred_app_quit_mode()")
                && main_src.contains("configure_app_lifecycle(")
                && main_src.contains("register_main_window_close_quit(")
                && main_src.contains("register_workspace_menu_actions("),
            "main.rs must configure LastWindowClosed quit mode, app lifecycle menus/shortcuts, main window close quit guard, and global workspace menu actions"
        );

        let prod_src = include_str!("workspace.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]");
        let new_src = prod_src
            .split("impl RustduckWorkspace {")
            .nth(1)
            .and_then(|s| s.split("pub fn release_all_resources").next())
            .expect("RustduckWorkspace::new body");
        assert!(
            new_src.contains("refresh_macos_app_menus(cx)"),
            "RustduckWorkspace::new must sync macOS app menus with initial persisted language"
        );
        let set_lang_src = prod_src
            .split("pub fn set_language(")
            .nth(1)
            .and_then(|s| s.split("pub fn toggle_language(").next())
            .expect("RustduckWorkspace::set_language body");
        assert!(
            set_lang_src.contains("refresh_macos_app_menus(cx)"),
            "RustduckWorkspace::set_language must refresh macOS app menus on runtime language switch"
        );
    }

    #[test]
    fn test_macos_app_menus_bilingual_labels_and_order() {
        for (lang, expected_check_label) in [
            (AppLanguage::ZhCn, "检查更新…"),
            (AppLanguage::EnUs, "Check for Updates…"),
        ] {
            let menus = build_macos_app_menus_for_language(lang);
            assert_eq!(menus.len(), 1);
            assert_eq!(menus[0].name.as_ref(), "Rustduck");
            assert_eq!(menus[0].items.len(), 3);

            match &menus[0].items[0] {
                gpui_kit::MenuItem::Action { name, action, .. } => {
                    assert_eq!(name.as_ref(), expected_check_label);
                    assert_eq!(name.as_ref(), I18n::new(lang).menu_check_for_updates());
                    assert!(action.partial_eq(&CheckForUpdates));
                }
                _ => panic!("item 0 must be CheckForUpdates action for {lang:?}"),
            }
            assert!(
                matches!(menus[0].items[1], gpui_kit::MenuItem::Separator),
                "item 1 must be Separator for {lang:?}"
            );
            match &menus[0].items[2] {
                gpui_kit::MenuItem::Action { name, action, .. } => {
                    assert_eq!(name.as_ref(), "Quit Rustduck");
                    assert!(action.partial_eq(&QuitApp));
                }
                _ => panic!("item 2 must be QuitApp action for {lang:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_resolve_reconnect_target_path_preserves_current_dir_and_falls_back_cleanly() {
        use async_trait::async_trait;
        use tokio::io::{AsyncRead, AsyncWrite};

        assert_eq!(
            resolve_reconnect_target_path("/var/log/nginx", "/home/deploy"),
            "/var/log/nginx"
        );
        assert_eq!(
            resolve_reconnect_target_path("   ", "/home/deploy"),
            "/home/deploy"
        );
        assert_eq!(resolve_reconnect_target_path("var/log/", "/"), "/var/log");

        struct MockReconnectBackend {
            valid_dir: String,
        }

        #[async_trait]
        impl StorageBackend for MockReconnectBackend {
            fn protocol_name(&self) -> &'static str {
                "MockSFTP"
            }
            async fn connect_and_verify(&self) -> anyhow::Result<String> {
                Ok("/home/deploy".into())
            }
            async fn list_dir(&self, path: &str) -> anyhow::Result<Vec<FileEntry>> {
                if path == self.valid_dir || path == "/home/deploy" {
                    Ok(vec![FileEntry {
                        name: "app.log".into(),
                        path: format!("{path}/app.log"),
                        kind: FileKind::File,
                        size: 128,
                        modified_unix: None,
                        permissions: None,
                    }])
                } else {
                    anyhow::bail!("No such file: {path}")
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
                _remote_path: &str,
                _dst: &mut (dyn AsyncWrite + Unpin + Send),
                _on_progress: crate::storage::ProgressCallback,
                _cancel: CancellationToken,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            async fn upload_stream(
                &self,
                _src: &mut (dyn AsyncRead + Unpin + Send),
                _total_size: Option<u64>,
                _remote_path: &str,
                _on_progress: crate::storage::ProgressCallback,
                _cancel: CancellationToken,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let backend = MockReconnectBackend {
            valid_dir: "/var/log/nginx".into(),
        };
        let (kept_path, entries) =
            list_dir_with_reconnect_fallback(&backend, "/var/log/nginx", "/home/deploy")
                .await
                .unwrap();
        assert_eq!(kept_path, "/var/log/nginx");
        assert_eq!(entries.len(), 1);

        let (fallback_path, root_entries) =
            list_dir_with_reconnect_fallback(&backend, "/deleted/subdir", "/home/deploy")
                .await
                .unwrap();
        assert_eq!(fallback_path, "/home/deploy");
        assert_eq!(root_entries.len(), 1);

        let dual_pane_src = include_str!("dual_pane_view.rs");
        assert!(
            !dual_pane_src.contains("render_connected_session_toolbar")
                && !dual_pane_src.contains("back-to-bookmarks")
                && !dual_pane_src.contains("sync-refresh-both"),
            "redundant top session toolbar must be completely removed from dual_pane_view.rs"
        );
        assert!(
            dual_pane_src.contains("disconnect-remote-session")
                && dual_pane_src.contains("reconnect-remote-btn"),
            "compact remote disconnect action and inline reconnect banner must be wired in dual_pane_view.rs"
        );
    }

    #[test]
    fn test_collect_remote_item_urls_joins_multi_select_and_handles_empty_and_errors() {
        use crate::storage::RemoteUrlKind;
        use crate::storage::s3::S3Backend;
        use crate::storage::sftp::SftpBackend;

        let s3_cfg = S3Config {
            preset: S3Preset::AwsS3,
            endpoint: "https://s3.us-west-2.amazonaws.com".to_string(),
            region: "us-west-2".to_string(),
            access_key_id: "AKID_DEMO".to_string(),
            bucket: Some("my-bucket".to_string()),
            initial_prefix: "/".to_string(),
            addressing_style: S3AddressingStyle::VirtualHosted,
            proxy_mode: ConnectionProxyMode::Direct,
            ..S3Config::default()
        };
        let s3_backend = S3Backend::new(s3_cfg, "secret-demo".to_string()).unwrap();
        let file_entries = vec![
            FileEntry {
                name: "b.txt".to_string(),
                path: "/folder/b.txt".to_string(),
                kind: FileKind::File,
                size: 10,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "a.txt".to_string(),
                path: "/folder/a.txt".to_string(),
                kind: FileKind::File,
                size: 20,
                modified_unix: None,
                permissions: None,
            },
        ];
        let s3_urls = collect_remote_item_urls(
            &s3_backend,
            &file_entries,
            RemoteUrlKind::S3Uri,
        )
        .unwrap();
        assert_eq!(
            s3_urls,
            vec![
                "s3://my-bucket/folder/b.txt".to_string(),
                "s3://my-bucket/folder/a.txt".to_string(),
            ]
        );

        assert!(
            collect_remote_item_urls(
                &s3_backend,
                &file_entries,
                RemoteUrlKind::S3Presigned { expires_secs: 0 },
            )
            .is_err()
        );

        let dir_entries = vec![FileEntry {
            name: "folder".to_string(),
            path: "/folder".to_string(),
            kind: FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        }];
        let dir_presigned = collect_remote_item_urls(
            &s3_backend,
            &dir_entries,
            RemoteUrlKind::S3Presigned { expires_secs: 3600 },
        )
        .unwrap();
        assert!(dir_presigned.is_empty());

        let sftp_cfg = SftpConfig {
            host: "host".to_string(),
            port: 22,
            username: "user".to_string(),
            ..SftpConfig::default()
        };
        let sftp_backend = SftpBackend::new(sftp_cfg, String::new()).unwrap();
        let sftp_entries = vec![
            FileEntry {
                name: "a".to_string(),
                path: "/a".to_string(),
                kind: FileKind::File,
                size: 1,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "b".to_string(),
                path: "/b".to_string(),
                kind: FileKind::File,
                size: 2,
                modified_unix: None,
                permissions: None,
            },
        ];
        let sftp_urls = collect_remote_item_urls(
            &sftp_backend,
            &sftp_entries,
            RemoteUrlKind::SftpScp,
        )
        .unwrap();
        assert_eq!(
            sftp_urls,
            vec!["user@host:/a".to_string(), "user@host:/b".to_string()]
        );
    }

    #[test]
    fn test_copy_remote_url_status_message_error_classification() {
        use crate::storage::RemoteUrlKind;

        for lang in [AppLanguage::ZhCn, AppLanguage::EnUs] {
            let t = I18n::new(lang);
            assert!(!is_error_status_message(
                &t.msg_copied_remote_url(1, RemoteUrlKind::Default)
            ));
            assert!(!is_error_status_message(&t.msg_copied_remote_url(
                2,
                RemoteUrlKind::S3Presigned { expires_secs: 3600 }
            )));
            assert!(is_error_status_message(&t.msg_copy_url_unavailable()));
            assert!(is_error_status_message(&t.msg_copy_url_failed(&"expired")));
        }
    }

    #[test]
    fn test_update_modal_occludes_native_lists_and_blocks_listing_escape() {
        // Pure helper logic: update_modal_open alone hides native lists and blocks listing Esc.
        assert!(!should_hide_native_file_lists(true, false, false, false));
        assert!(should_hide_native_file_lists(true, false, false, true));
        assert!(should_hide_native_file_lists(true, true, false, false));
        assert!(should_hide_native_file_lists(true, false, true, false));
        assert!(should_hide_native_file_lists(false, false, false, false));

        assert!(can_cancel_pane_listing_on_escape(true, false, false, false));
        assert!(!can_cancel_pane_listing_on_escape(true, false, false, true));
        assert!(!can_cancel_pane_listing_on_escape(true, true, false, false));
        assert!(!can_cancel_pane_listing_on_escape(true, false, true, false));
        assert!(!can_cancel_pane_listing_on_escape(false, false, false, false));

        // Source wiring checks in RustduckWorkspace::render and finish_update_install.
        let prod_src = include_str!("workspace.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]");

        let render_src = prod_src
            .split("impl Render for RustduckWorkspace")
            .nth(1)
            .expect("Render impl for RustduckWorkspace");
        assert!(
            render_src.contains("should_hide_native_file_lists")
                && render_src.contains("self.update_modal_open")
                && render_src.contains("self.native_file_list_host.hide_all()"),
            "RustduckWorkspace::render must hide native lists when self.update_modal_open is true"
        );
        assert!(
            render_src.contains("can_cancel_pane_listing_on_escape")
                && render_src.contains("let can_cancel_listing ="),
            "RustduckWorkspace::render must disable can_cancel_listing when self.update_modal_open is true"
        );

        // NativeFileListElement in dual_pane_view.rs runs during GPUI paint() AFTER render()'s
        // hide_all(), so it MUST also hide native lists when ws.update_modal_open is true.
        let dual_pane_src = include_str!("dual_pane_view.rs");
        let table_src = dual_pane_src
            .split("fn render_pane_file_table(")
            .nth(1)
            .and_then(|s| s.split("fn render_pane_footer(").next())
            .expect("render_pane_file_table body in dual_pane_view.rs");
        assert!(
            table_src.contains("ws.update_modal_open")
                && table_src.contains("should_hide_native_file_lists"),
            "render_pane_file_table must use should_hide_native_file_lists(..., ws.update_modal_open) so NativeFileListElement::paint cannot re-show native OS lists over the update modal"
        );

        let apply_and_finish_src = prod_src
            .split("fn apply_prepared_update_and_quit(")
            .nth(1)
            .and_then(|s| s.split("fn start_previous_update_cleanup(").next())
            .expect("apply_prepared_update_and_quit and finish_update_install body");
        assert!(
            !apply_and_finish_src.contains("open_url_in_browser"),
            "apply_prepared_update_and_quit / finish_update_install must never auto-open the external browser on failure or cancel"
        );
    }

    #[test]
    fn test_resolve_update_check_dispatch_supersedes_auto_and_guards_busy_install() {
        // Busy install blocks every check (auto or manual, checking or idle).
        for is_checking in [false, true] {
            for in_flight_is_manual in [false, true] {
                for requested_manual in [false, true] {
                    assert_eq!(
                        resolve_update_check_dispatch(
                            is_checking,
                            in_flight_is_manual,
                            true,
                            false,
                            requested_manual,
                        ),
                        UpdateCheckDispatchAction::Ignore
                    );
                }
            }
        }

        // Not checking & not busy: both auto and manual start a new check.
        assert_eq!(
            resolve_update_check_dispatch(false, false, false, false, false),
            UpdateCheckDispatchAction::StartNew
        );
        assert_eq!(
            resolve_update_check_dispatch(false, false, false, true, true),
            UpdateCheckDispatchAction::StartNew
        );

        // Auto check requested while any check is in flight is ignored.
        assert_eq!(
            resolve_update_check_dispatch(true, false, false, false, false),
            UpdateCheckDispatchAction::Ignore
        );
        assert_eq!(
            resolve_update_check_dispatch(true, true, false, false, false),
            UpdateCheckDispatchAction::Ignore
        );

        // Manual check supersedes an in-flight background auto-check!
        assert_eq!(
            resolve_update_check_dispatch(true, false, false, false, true),
            UpdateCheckDispatchAction::StartNew
        );
        assert_eq!(
            resolve_update_check_dispatch(true, false, false, true, true),
            UpdateCheckDispatchAction::StartNew
        );

        // Manual check over an already in-flight manual check deduplicates while upgrading modal
        // open and clearing a Failed install state when needed.
        assert_eq!(
            resolve_update_check_dispatch(true, true, false, false, true),
            UpdateCheckDispatchAction::KeepInFlight {
                clear_failed_install: false,
                upgrade_open_modal: true,
            }
        );
        assert_eq!(
            resolve_update_check_dispatch(true, true, false, true, true),
            UpdateCheckDispatchAction::KeepInFlight {
                clear_failed_install: true,
                upgrade_open_modal: true,
            }
        );

        // Source checks: no 256 KiB throttle bypass and no hardcoded staged-missing English string.
        let prod_src = include_str!("workspace.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]");
        let install_src = prod_src
            .split("pub fn start_update_install(")
            .nth(1)
            .and_then(|s| s.split("fn apply_prepared_update_and_quit(").next())
            .expect("start_update_install body");
        assert!(
            !install_src.contains("256 * 1024"),
            "start_update_install must throttle strictly by time interval and completion without a 256 KiB bypass"
        );
        let confirm_src = prod_src
            .split("pub fn confirm_restart_to_apply_update(")
            .nth(1)
            .and_then(|s| s.split("pub fn trigger_update_check(").next())
            .expect("confirm_restart_to_apply_update body");
        assert!(
            confirm_src.contains("update_error_staged_missing()"),
            "confirm_restart_to_apply_update must use localized update_error_staged_missing()"
        );
    }

    #[test]
    fn test_format_pane_delete_label_single_and_batch_bilingual() {
        let zh = I18n::new(AppLanguage::ZhCn);
        let en = I18n::new(AppLanguage::EnUs);

        // Single target
        assert_eq!(format_pane_delete_label(1, 0, 0, 0, zh), "正在删除…");
        assert_eq!(format_pane_delete_label(1, 0, 0, 0, en), "Deleting…");
        assert_eq!(format_pane_delete_label(1, 0, 0, 3, zh), "正在删除… 3s");
        assert_eq!(format_pane_delete_label(1, 0, 0, 3, en), "Deleting… 3s");
        assert_eq!(
            format_pane_delete_label(1, 0, 48, 0, zh),
            "正在删除… 已删 48 项"
        );
        assert_eq!(
            format_pane_delete_label(1, 0, 48, 0, en),
            "Deleting… 48 deleted"
        );
        assert_eq!(
            format_pane_delete_label(1, 0, 48, 12, zh),
            "正在删除… 已删 48 项 · 12s"
        );
        assert_eq!(
            format_pane_delete_label(1, 0, 48, 12, en),
            "Deleting… 48 deleted · 12s"
        );

        // Multi-target flat vs recursive
        assert_eq!(
            format_pane_delete_label(5, 1, 1, 4, zh),
            "正在删除 (2/5) · 4s"
        );
        assert_eq!(
            format_pane_delete_label(5, 1, 1, 4, en),
            "Deleting (2/5) · 4s"
        );
        assert_eq!(format_pane_delete_label(5, 1, 1, 0, zh), "正在删除 (2/5)");
        assert_eq!(format_pane_delete_label(5, 1, 1, 0, en), "Deleting (2/5)");
        assert_eq!(
            format_pane_delete_label(5, 1, 48, 12, zh),
            "正在删除 (2/5 · 已删 48 项) · 12s"
        );
        assert_eq!(
            format_pane_delete_label(5, 1, 48, 12, en),
            "Deleting (2/5 · 48 deleted) · 12s"
        );

        // Completed targets clamped to total_targets
        assert_eq!(
            format_pane_delete_label(3, 3, 10, 2, zh),
            "正在删除 (3/3 · 已删 10 项) · 2s"
        );
        assert_eq!(
            format_pane_delete_label(3, 3, 10, 2, en),
            "Deleting (3/3 · 10 deleted) · 2s"
        );

        // Listing label helper parity
        assert_eq!(format_pane_listing_label(0, zh), "加载中…");
        assert_eq!(format_pane_listing_label(3, zh), "加载中… 3s");
        assert_eq!(format_pane_listing_label(0, en), "Loading…");
        assert_eq!(format_pane_listing_label(3, en), "Loading… 3s");
    }

    #[test]
    fn test_resolve_post_delete_refresh_plan_exact_subpath_and_unrelated() {
        let remote_dirs = vec!["/bucket/a/dir".to_string()];
        assert_eq!(
            resolve_post_delete_refresh_plan("/bucket/a", "/bucket/a", &remote_dirs, false),
            PostDeleteRefreshPlan::RefreshCurrent
        );
        assert_eq!(
            resolve_post_delete_refresh_plan("/bucket/a/dir/sub", "/bucket/a", &remote_dirs, false),
            PostDeleteRefreshPlan::RefreshCurrentWithFallback("/bucket/a".to_string())
        );
        assert_eq!(
            resolve_post_delete_refresh_plan("/bucket/a/dir", "/bucket/a", &remote_dirs, false),
            PostDeleteRefreshPlan::RefreshCurrentWithFallback("/bucket/a".to_string())
        );
        // Prefix boundary trap: /bucket/a/dir-backup is NOT inside /bucket/a/dir
        assert_eq!(
            resolve_post_delete_refresh_plan(
                "/bucket/a/dir-backup",
                "/bucket/a",
                &remote_dirs,
                false
            ),
            PostDeleteRefreshPlan::Skip
        );
        assert_eq!(
            resolve_post_delete_refresh_plan("/bucket/other", "/bucket/a", &remote_dirs, false),
            PostDeleteRefreshPlan::Skip
        );

        // Local paths (case-insensitive & slash normalization on Windows)
        let local_dirs = vec![r"C:\tmp\dir".to_string()];
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_post_delete_refresh_plan(r"C:\Tmp\Dir\Sub", r"c:/tmp", &local_dirs, true),
                PostDeleteRefreshPlan::RefreshCurrentWithFallback(r"c:/tmp".to_string())
            );
            assert_eq!(
                resolve_post_delete_refresh_plan(r"c:/TMP/", r"C:\tmp", &local_dirs, true),
                PostDeleteRefreshPlan::RefreshCurrent
            );
            assert_eq!(
                resolve_post_delete_refresh_plan(r"C:\Tmp\Dir2", r"C:\Tmp", &local_dirs, true),
                PostDeleteRefreshPlan::Skip
            );
        }
        #[cfg(not(windows))]
        {
            let posix_dirs = vec!["/tmp/dir".to_string()];
            assert_eq!(
                resolve_post_delete_refresh_plan("/tmp/dir/sub", "/tmp", &posix_dirs, true),
                PostDeleteRefreshPlan::RefreshCurrentWithFallback("/tmp".to_string())
            );
            assert_eq!(
                resolve_post_delete_refresh_plan("/tmp/dir2", "/tmp", &posix_dirs, true),
                PostDeleteRefreshPlan::Skip
            );
        }
    }

    #[test]
    fn test_pane_delete_op_drop_cancels_token() {
        let cancel = CancellationToken::new();
        let progress = Arc::new(PaneDeleteProgress::new(2));
        let op = PaneDeleteOp {
            generation: 1,
            origin_path: "/docs".to_string(),
            dir_targets: vec!["/docs/sub".to_string()],
            started_at: std::time::Instant::now(),
            revealed: false,
            progress,
            cancel: cancel.clone(),
        };
        assert!(!cancel.is_cancelled());
        drop(op);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn test_should_reconcile_trailing_cancelled_delete() {
        assert!(!should_reconcile_trailing_cancelled_delete(
            CANCELLED_SNAPSHOT_UNSET,
            5
        ));
        assert!(!should_reconcile_trailing_cancelled_delete(5, 5));
        assert!(!should_reconcile_trailing_cancelled_delete(5, 4));
        assert!(should_reconcile_trailing_cancelled_delete(5, 6));
    }

    #[tokio::test]
    async fn test_execute_batch_delete_targets_cancel_stops_remaining_and_partial_error_continues() {
        use crate::storage::{DeleteProgressCallback, OperationCancelledError, ProgressCallback};
        use std::sync::Mutex;
        use tokio::io::{AsyncRead, AsyncWrite};

        enum MockStep {
            OkCount(u64),
            OkAndCancel(u64),
            Fail(&'static str),
        }

        struct ScriptedDeleteBackend {
            steps: Mutex<std::collections::HashMap<String, MockStep>>,
            called: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl StorageBackend for ScriptedDeleteBackend {
            fn protocol_name(&self) -> &'static str {
                "Scripted"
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
                Ok(())
            }
            async fn remove_with_progress(
                &self,
                path: &str,
                _is_dir: bool,
                on_deleted: DeleteProgressCallback,
                cancel: CancellationToken,
            ) -> anyhow::Result<()> {
                if cancel.is_cancelled() {
                    return Err(OperationCancelledError.into());
                }
                self.called.lock().unwrap().push(path.to_string());
                let step = self.steps.lock().unwrap().remove(path);
                match step {
                    Some(MockStep::OkCount(n)) => {
                        on_deleted(n);
                        Ok(())
                    }
                    Some(MockStep::OkAndCancel(n)) => {
                        on_deleted(n);
                        cancel.cancel();
                        Ok(())
                    }
                    Some(MockStep::Fail(msg)) => Err(anyhow::anyhow!("{msg}")),
                    None => Ok(()),
                }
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

        // Case A: cancel mid-batch stops remaining targets immediately
        let called_a = Arc::new(Mutex::new(Vec::new()));
        let mut steps_a = std::collections::HashMap::new();
        steps_a.insert("/a".to_string(), MockStep::OkAndCancel(2));
        steps_a.insert("/b".to_string(), MockStep::OkCount(5));
        steps_a.insert("/c".to_string(), MockStep::OkCount(5));
        let backend_a: Arc<dyn StorageBackend> = Arc::new(ScriptedDeleteBackend {
            steps: Mutex::new(steps_a),
            called: called_a.clone(),
        });
        let progress_a = Arc::new(PaneDeleteProgress::new(3));
        let cancel_a = CancellationToken::new();
        let outcome_a = execute_batch_delete_targets(
            backend_a,
            vec![
                ("/a".to_string(), true),
                ("/b".to_string(), true),
                ("/c".to_string(), false),
            ],
            progress_a.clone(),
            cancel_a,
        )
        .await;
        assert!(outcome_a.cancelled);
        assert_eq!(outcome_a.deleted_items, 2);
        assert_eq!(
            progress_a
                .completed_targets
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(*called_a.lock().unwrap(), vec!["/a".to_string()]);

        // Case B: partial non-cancel failure continues to remaining targets
        let called_b = Arc::new(Mutex::new(Vec::new()));
        let mut steps_b = std::collections::HashMap::new();
        steps_b.insert("/a".to_string(), MockStep::OkCount(1));
        steps_b.insert("/b".to_string(), MockStep::Fail("AccessDenied"));
        steps_b.insert("/c".to_string(), MockStep::OkCount(3));
        let backend_b: Arc<dyn StorageBackend> = Arc::new(ScriptedDeleteBackend {
            steps: Mutex::new(steps_b),
            called: called_b.clone(),
        });
        let progress_b = Arc::new(PaneDeleteProgress::new(3));
        let outcome_b = execute_batch_delete_targets(
            backend_b,
            vec![
                ("/a".to_string(), false),
                ("/b".to_string(), true),
                ("/c".to_string(), true),
            ],
            progress_b.clone(),
            CancellationToken::new(),
        )
        .await;
        assert!(!outcome_b.cancelled);
        assert_eq!(outcome_b.deleted_items, 4);
        assert_eq!(outcome_b.failed_targets, 1);
        assert!(outcome_b
            .first_err
            .as_deref()
            .is_some_and(|e| e.contains("AccessDenied")));
        assert_eq!(
            progress_b
                .completed_targets
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
        assert_eq!(
            *called_b.lock().unwrap(),
            vec!["/a".to_string(), "/b".to_string(), "/c".to_string()]
        );
    }

    #[test]
    fn test_select_active_pane_activity_prioritizes_deleting_over_listing() {
        let zh = I18n::new(AppLanguage::ZhCn);
        let en = I18n::new(AppLanguage::EnUs);

        // Both revealed -> Deleting wins over Listing
        let both = select_active_pane_activity(Some(5), Some((3, 1, 24, 9)), zh)
            .expect("expected active activity");
        assert_eq!(both.kind, PaneActivityKind::Deleting);
        assert_eq!(both.label, "正在删除 (2/3 · 已删 24 项) · 9s");
        assert_eq!(both.cancel_tooltip, zh.cancel_delete_tooltip());

        // Only Listing revealed -> Listing shown
        let listing_only =
            select_active_pane_activity(Some(2), None, en).expect("expected listing activity");
        assert_eq!(listing_only.kind, PaneActivityKind::Listing);
        assert_eq!(listing_only.label, "Loading… 2s");
        assert_eq!(listing_only.cancel_tooltip, en.cancel_listing_tooltip());

        // Neither revealed -> None
        assert_eq!(select_active_pane_activity(None, None, zh), None);
    }

    #[test]
    fn test_workspace_delete_wiring_covers_escape_cancel_reentrancy_and_lifecycle_cleanup() {
        let prod_src = include_str!("workspace.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]");

        // Native Esc event routes through cancel_pane_pending_op
        let native_ev_src = prod_src
            .split("NativePaneEvent::CancelPending")
            .nth(1)
            .and_then(|s| s.split("NativePaneEvent::SortChanged").next())
            .expect("CancelPending arm");
        assert!(
            native_ev_src.contains("cancel_pane_pending_op"),
            "CancelPending must dispatch cancel_pane_pending_op"
        );

        // GPUI Escape handler keeps can_cancel_pane_listing_on_escape and cancels pending op
        let render_src = prod_src
            .split("impl Render for RustduckWorkspace")
            .nth(1)
            .expect("Render impl");
        assert!(
            render_src.contains("has_cancellable_pending_op")
                && render_src.contains("cancel_pane_pending_op"),
            "RustduckWorkspace::render Esc handler must check has_cancellable_pending_op and call cancel_pane_pending_op"
        );

        // Lifecycle cleanup clears delete ops on connect, disconnect, reconnect, close_tab, release_all_resources
        for (fn_sig, next_sig, required_field) in [
            ("pub fn connect_tab(", "pub fn reconnect_remote_session(", "remote_delete = None"),
            ("pub fn reconnect_remote_session(", "pub fn dismiss_remote_error_banner(", "remote_delete = None"),
            ("pub fn disconnect_tab(", "pub fn set_selected_paths(", "remote_delete = None"),
            ("pub fn close_tab(", "pub fn cancel_tab_connect_op(", "remote_delete = None"),
            ("pub fn release_all_resources(", "pub fn set_auto_check_updates(", "remote_delete = None"),
        ] {
            let body = prod_src
                .split(fn_sig)
                .nth(1)
                .and_then(|s| s.split(next_sig).next())
                .unwrap_or_else(|| panic!("missing function section {fn_sig}"));
            assert!(
                body.contains(required_field),
                "{fn_sig} must clear `{required_field}`"
            );
        }

        // Re-entrancy guard in open_delete_confirm, open_delete_selected_confirm, delete_entries
        for (fn_sig, next_sig) in [
            ("pub fn open_delete_confirm(", "pub fn open_delete_selected_confirm("),
            ("pub fn open_delete_selected_confirm(", "pub fn cancel_inline_action("),
            ("pub fn delete_entries(", "pub fn enqueue_file_transfer("),
        ] {
            let body = prod_src
                .split(fn_sig)
                .nth(1)
                .and_then(|s| s.split(next_sig).next())
                .unwrap_or_else(|| panic!("missing function section {fn_sig}"));
            assert!(
                body.contains("msg_delete_already_in_progress"),
                "{fn_sig} must guard against concurrent delete on the same pane"
            );
        }

        // dual_pane_view reuses PaneActivityKind::Deleting with accent_red() and cancel_pane_delete
        let dual_pane_src = include_str!("dual_pane_view.rs");
        assert!(
            dual_pane_src.contains("PaneActivityKind::Deleting")
                && dual_pane_src.contains("accent_red()")
                && dual_pane_src.contains("cancel_pane_delete"),
            "dual_pane_view.rs must render PaneActivityKind::Deleting with accent_red() and cancel_pane_delete"
        );
    }

    #[test]
    fn test_reconnect_completion_and_stale_backend_delete_guard() {
        let backend_a: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let backend_b: Arc<dyn StorageBackend> = Arc::new(LocalFileSystem::new());
        let weak_a = Arc::downgrade(&backend_a);

        // Local delete (origin = None) always matches
        assert!(is_same_remote_backend(None, None));
        assert!(is_same_remote_backend(Some(&backend_a), None));

        // Same live remote backend matches
        assert!(is_same_remote_backend(Some(&backend_a), Some(&weak_a)));

        // Disconnected or replaced backend does NOT match
        assert!(!is_same_remote_backend(None, Some(&weak_a)));
        assert!(!is_same_remote_backend(Some(&backend_b), Some(&weak_a)));

        // Dropped origin backend does NOT match
        drop(backend_a);
        assert!(!is_same_remote_backend(Some(&backend_b), Some(&weak_a)));

        let prod_src = include_str!("workspace.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]");

        // reconnect_remote_session must clear remote_delete both at entry AND on completion
        let reconnect_src = prod_src
            .split("pub fn reconnect_remote_session(")
            .nth(1)
            .and_then(|s| s.split("pub fn dismiss_remote_error_banner(").next())
            .expect("reconnect_remote_session body");
        assert!(
            reconnect_src.matches("remote_delete = None").count() >= 2,
            "reconnect_remote_session must clear remote_delete both on start and on completion"
        );

        // delete_entries completion must guard against replaced/disconnected remote backend
        let delete_src = prod_src
            .split("pub fn delete_entries(")
            .nth(1)
            .and_then(|s| s.split("pub fn enqueue_file_transfer(").next())
            .expect("delete_entries body");
        assert!(
            delete_src.contains("is_same_remote_backend"),
            "delete_entries completion must verify is_same_remote_backend before mutating tab state"
        );
    }
}
