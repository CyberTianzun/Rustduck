//! Update checks and in-place self-update, backed by the signed `update-manifest.json`
//! published with every stable GitHub Release (see the `rustduck-updater` crate).

use std::path::PathBuf;

use rustduck_updater::{
    AppKind, AvailableUpdate, CheckConfig, CheckOutcome, DownloadError, DownloadProgress,
    ProxyConfig, StagedUpdate, TargetArtifact,
};

use crate::i18n::i18n;
use crate::storage::proxy::ResolvedProxy;

pub const GITHUB_RELEASES_PAGE_URL: &str = "https://github.com/CyberTianzun/Rustduck/releases";
pub const DAILY_UPDATE_CHECK_INTERVAL_SECS: i64 = 86_400;

/// The updater application identity used for manifest target keys and state files.
pub const UPDATER_APP: AppKind = AppKind::Rustduck;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateCheckState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        checked_at_unix: i64,
    },
    /// A newer stable release was found in the verified manifest. `can_self_apply` and
    /// `artifact` say whether it can be downloaded and installed in place on this platform.
    UpdateAvailable(AvailableUpdate),
    Failed(String),
}

/// Progress of an in-place download + install started from the UI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateInstallState {
    #[default]
    Idle,
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    /// Download verified and staged; the apply helper is being launched and the app will quit.
    Installing { version: String },
    /// The last install attempt (or a previous run's apply helper) failed.
    Failed(String),
}

impl UpdateInstallState {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Installing { .. })
    }
}

/// Everything needed to hand a verified, staged update to the apply helper.
#[derive(Debug)]
pub struct PreparedUpdate {
    pub staged: StagedUpdate,
    pub target_exe: PathBuf,
    pub cache_root: PathBuf,
}

/// Maps a signed-manifest check outcome to the UI state.
pub fn state_from_outcome(outcome: CheckOutcome) -> UpdateCheckState {
    match outcome {
        // Rustduck has no "skip this version" UI, so nothing is ever skipped; always show it.
        CheckOutcome::UpdateAvailable { update, .. } => UpdateCheckState::UpdateAvailable(update),
        CheckOutcome::UpToDate { checked_at, .. } => UpdateCheckState::UpToDate {
            checked_at_unix: i64::try_from(checked_at).unwrap_or(i64::MAX),
        },
    }
}

/// Maps Rustduck's resolved global proxy setting into the updater crate's [`ProxyConfig`].
pub fn map_resolved_proxy_to_updater(proxy: &ResolvedProxy) -> ProxyConfig {
    match proxy {
        ResolvedProxy::System => ProxyConfig::System,
        ResolvedProxy::Direct => ProxyConfig::Direct,
        ResolvedProxy::Custom(url) => ProxyConfig::Custom(url.clone()),
    }
}

/// Fetches `update-manifest.json` + `.sig` from the latest GitHub Release, verifies the Ed25519
/// signature against the compiled-in public key, and selects this platform's artifact.
pub async fn check_signed_manifest(
    current_version: &str,
    manual: bool,
) -> anyhow::Result<UpdateCheckState> {
    let mut cfg = CheckConfig::for_app(UPDATER_APP, current_version)?;
    cfg.proxy = map_resolved_proxy_to_updater(&crate::storage::proxy::resolve_global_proxy());
    let outcome = rustduck_updater::check_now(&cfg, manual).await?;
    Ok(state_from_outcome(outcome))
}

/// Checks that the install location is writable, downloads the pinned archive (size + SHA-256
/// verified), stages it, and re-checks writability. Errors are localized for direct display.
pub async fn download_and_prepare_update(
    current_version: &str,
    update_version: &str,
    artifact: &TargetArtifact,
    on_progress: impl Fn(DownloadProgress) + Send + 'static,
) -> Result<PreparedUpdate, String> {
    let t = i18n();
    let preflight = tokio::task::spawn_blocking(|| -> Result<(PathBuf, PathBuf), String> {
        let t = i18n();
        let current_exe =
            std::env::current_exe().map_err(|e| t.update_error_locate_exe(&e.to_string()))?;
        let target_exe = rustduck_updater::preflight_writable(&current_exe)
            .map_err(|e| format_download_error(&e))?;
        let cache_root = rustduck_updater::updates_cache_dir()
            .map_err(|e| t.update_error_cache_dir(&format!("{e:#}")))?;
        Ok((target_exe, cache_root))
    })
    .await
    .map_err(|e| t.update_error_other(&format!("preflight task failed: {e}")))?;
    let (target_exe, cache_root) = preflight?;

    let proxy = map_resolved_proxy_to_updater(&crate::storage::proxy::resolve_global_proxy());
    let client =
        rustduck_updater::build_download_http_client_with_proxy(current_version, false, &proxy)
            .map_err(|e| t.update_error_other(&format!("{e:#}")))?;

    // Nothing in the UI cancels a running download; keep the sender alive for the whole
    // download so the receiver never observes a closed channel.
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let staged = rustduck_updater::download_and_stage(
        &client,
        UPDATER_APP,
        update_version,
        artifact,
        &cache_root,
        cancel_rx,
        on_progress,
    )
    .await
    .map_err(|e| format_download_error(&e))?;

    let check_target = target_exe.clone();
    let post_check = tokio::task::spawn_blocking(move || {
        rustduck_updater::preflight_writable(&check_target).map_err(|e| format_download_error(&e))
    })
    .await
    .map_err(|e| t.update_error_other(&format!("preflight task failed: {e}")))
    .and_then(|res| res);
    if let Err(msg) = post_check {
        let staging_dir = staged.staging_dir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staging_dir)).await;
        return Err(msg);
    }

    Ok(PreparedUpdate {
        staged,
        target_exe,
        cache_root,
    })
}

/// Best-effort removal of leftovers from a previous self-update. Returns the localized error of
/// a previous apply that rolled back, if any. Blocking; call off the UI thread.
pub fn cleanup_after_previous_update() -> Option<String> {
    let current_exe = std::env::current_exe().ok()?;
    let cache_root = rustduck_updater::updates_cache_dir().ok()?;
    let err = rustduck_updater::cleanup_after_start(&current_exe, &cache_root)?;
    eprintln!("rustduck: previous self-update failed and was rolled back: {err}");
    Some(i18n().about_update_previous_failed(&err))
}

pub fn format_download_error(err: &DownloadError) -> String {
    let t = i18n();
    match err {
        DownloadError::NotWritable { path, source } => {
            t.update_error_not_writable(&path.display().to_string(), &source.to_string())
        }
        DownloadError::AppTranslocated { .. } => t.update_error_app_translocated().to_string(),
        DownloadError::NotInAppBundle { .. } => t.update_error_not_in_app_bundle().to_string(),
        DownloadError::Cancelled => t.update_error_cancelled().to_string(),
        DownloadError::SizeMismatch { expected, actual } => {
            t.update_error_size_mismatch(*expected, *actual)
        }
        DownloadError::HashMismatch { .. } => t.update_error_hash_mismatch().to_string(),
        DownloadError::UnsafeArchivePath(entry) => t.update_error_unsafe_path(entry),
        DownloadError::BinaryNotFound(binary) => t.update_error_binary_not_found(binary),
        DownloadError::Other(inner) => t.update_error_other(&format!("{inner:#}")),
    }
}

/// Percentage (0..=100) of a download in progress; 0 when the total is unknown.
pub fn progress_percent(downloaded: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    let pct = u128::from(downloaded) * 100 / u128::from(total);
    pct.min(100) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_update(can_self_apply: bool) -> AvailableUpdate {
        AvailableUpdate {
            version: "0.4.0".to_string(),
            tag: "v0.4.0".to_string(),
            pub_date: "2026-12-01T00:00:00Z".to_string(),
            release_url: "https://github.com/CyberTianzun/Rustduck/releases/tag/v0.4.0".to_string(),
            notes: String::new(),
            artifact: None,
            can_self_apply,
        }
    }

    #[test]
    fn test_state_from_outcome_maps_available_and_up_to_date() {
        let update = sample_update(false);
        assert_eq!(
            state_from_outcome(CheckOutcome::UpdateAvailable {
                update: update.clone(),
                skipped: true,
            }),
            UpdateCheckState::UpdateAvailable(update)
        );
        assert_eq!(
            state_from_outcome(CheckOutcome::UpToDate {
                current_version: "0.3.0".to_string(),
                checked_at: 1_700_000_000,
            }),
            UpdateCheckState::UpToDate {
                checked_at_unix: 1_700_000_000
            }
        );
    }

    #[test]
    fn test_progress_percent_and_install_busy() {
        assert_eq!(progress_percent(0, 0), 0);
        assert_eq!(progress_percent(50, 200), 25);
        assert_eq!(progress_percent(300, 200), 100);
        assert_eq!(progress_percent(u64::MAX, u64::MAX), 100);
        assert!(!UpdateInstallState::Idle.is_busy());
        assert!(!UpdateInstallState::Failed("x".into()).is_busy());
        assert!(
            UpdateInstallState::Installing {
                version: "0.4.0".into()
            }
            .is_busy()
        );
    }

    #[test]
    fn test_updater_targets_rustduck_release_manifest() {
        assert_eq!(UPDATER_APP.id(), "rustduck");
        let cfg = CheckConfig::for_app(UPDATER_APP, "0.3.0").unwrap();
        assert!(
            cfg.manifest_url
                .contains("/CyberTianzun/Rustduck/releases/latest/")
        );
        assert!(!cfg.public_key_b64.is_empty());
    }

    #[test]
    fn test_map_resolved_proxy_and_macos_preflight_error_formatting() {
        use crate::storage::proxy::ResolvedProxy;
        use rustduck_updater::ProxyConfig;

        assert_eq!(
            map_resolved_proxy_to_updater(&ResolvedProxy::System),
            ProxyConfig::System
        );
        assert_eq!(
            map_resolved_proxy_to_updater(&ResolvedProxy::Direct),
            ProxyConfig::Direct
        );
        assert_eq!(
            map_resolved_proxy_to_updater(&ResolvedProxy::Custom(
                "socks5h://127.0.0.1:1080".into()
            )),
            ProxyConfig::Custom("socks5h://127.0.0.1:1080".into())
        );

        let translocated_msg = format_download_error(&DownloadError::AppTranslocated {
            path: PathBuf::from("/private/var/folders/x/AppTranslocation/ABC/d/Rustduck.app"),
        });
        assert!(!translocated_msg.trim().is_empty());

        let not_in_bundle_msg = format_download_error(&DownloadError::NotInAppBundle {
            path: PathBuf::from("/usr/local/bin/rustduck"),
        });
        assert!(!not_in_bundle_msg.trim().is_empty());
        assert_ne!(translocated_msg, not_in_bundle_msg);
    }
}
