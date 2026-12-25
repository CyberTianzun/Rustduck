//! Update checks and in-place self-update, backed by the signed `update-manifest.json`
//! published with every stable GitHub Release (see the `rustduck-updater` crate).

use std::path::PathBuf;

use rustduck_updater::{
    AppKind, AvailableUpdate, CheckConfig, CheckOutcome, DownloadError, DownloadProgress,
    ProxyConfig, StagedUpdate, TargetArtifact, UpdateState,
};

use crate::i18n::i18n;
use crate::models::{TransferStatus, TransferTask};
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
    /// `skipped` is `true` when an automatic check matched a user-skipped version.
    UpdateAvailable {
        update: AvailableUpdate,
        skipped: bool,
    },
    Failed(String),
}

/// Distinguishes a current download/apply failure from a rollback error reported on startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFailureKind {
    DownloadOrApply,
    PreviousRollback,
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
        bytes_per_sec: u64,
    },
    /// Download verified and staged; awaiting user confirmation before restarting and applying.
    ReadyToInstall {
        version: String,
        active_transfers: usize,
    },
    /// Download verified and staged; the apply helper is being launched and the app will quit.
    Installing { version: String },
    /// The last install attempt (or a previous run's apply helper) failed.
    Failed {
        message: String,
        release_url: Option<String>,
        kind: UpdateFailureKind,
    },
}

impl UpdateInstallState {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Downloading { .. } | Self::ReadyToInstall { .. } | Self::Installing { .. }
        )
    }
}

/// Everything needed to hand a verified, staged update to the apply helper.
#[derive(Debug)]
pub struct PreparedUpdate {
    pub staged: StagedUpdate,
    pub target_exe: PathBuf,
    pub cache_root: PathBuf,
}

/// Outcome of downloading, verifying, and staging an update package.
#[derive(Debug)]
pub enum UpdatePrepareOutcome {
    Prepared(PreparedUpdate),
    Cancelled,
    Failed(String),
}

/// Decides whether a verified download should apply immediately or wait for confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadCompletionAction {
    ApplyAndQuit,
    StageReadyToInstall { active_transfers: usize },
}

/// Counts queued or in-progress file transfers that would be interrupted by an app restart.
pub fn count_active_transfers(tasks: &[TransferTask]) -> usize {
    tasks
        .iter()
        .filter(|t| matches!(t.status, TransferStatus::Queued | TransferStatus::InProgress))
        .count()
}

/// Only quits and applies immediately when the update modal is visible and no transfers are active.
/// Background downloads (`modal_open == false`) never silently quit the app.
pub fn resolve_download_completion_action(
    modal_open: bool,
    active_transfers: usize,
) -> DownloadCompletionAction {
    if modal_open && active_transfers == 0 {
        DownloadCompletionAction::ApplyAndQuit
    } else {
        DownloadCompletionAction::StageReadyToInstall { active_transfers }
    }
}

/// Guards async download progress and completion callbacks against stale/cancelled generations.
pub fn is_current_download_generation(active_generation: u64, callback_generation: u64) -> bool {
    active_generation == callback_generation
}

/// Takes ownership of a staged update for immediate apply handoff, keeping its staging directory
/// intact so the detached `--apply-update` helper can consume it after quit.
pub fn take_for_apply(slot: &mut Option<PreparedUpdate>) -> Option<PreparedUpdate> {
    slot.take()
}

/// Deletes the temporary staging directory of an unconsumed [`PreparedUpdate`].
/// Blocking; call off the GPUI main thread (except during app quit cleanup).
pub fn discard_prepared_update(prepared: PreparedUpdate) {
    let _ = std::fs::remove_dir_all(&prepared.staged.staging_dir);
}

/// Takes and removes any unconsumed staged update stored in `slot`.
/// Returns `true` if a staged update was present and removed.
pub fn discard_staged_update(slot: &mut Option<PreparedUpdate>) -> bool {
    if let Some(prepared) = slot.take() {
        discard_prepared_update(prepared);
        true
    } else {
        false
    }
}

/// Persists `version` as the skipped update version in the updater state file.
/// Blocking; call off the GPUI main thread.
pub fn skip_update_version(version: &str) -> anyhow::Result<()> {
    let state_path = UpdateState::default_path(UPDATER_APP)?;
    let _ = UpdateState::set_skipped_version(&state_path, Some(version.to_string()))?;
    Ok(())
}

/// Maps a signed-manifest check outcome to the UI state, preserving the `skipped` flag.
pub fn state_from_outcome(outcome: CheckOutcome) -> UpdateCheckState {
    match outcome {
        CheckOutcome::UpdateAvailable { update, skipped } => {
            UpdateCheckState::UpdateAvailable { update, skipped }
        }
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
/// verified), stages it, and re-checks writability. Cancellations return
/// [`UpdatePrepareOutcome::Cancelled`]; failures carry localized messages for direct display.
pub async fn download_and_prepare_update(
    current_version: &str,
    update_version: &str,
    artifact: &TargetArtifact,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
    on_progress: impl Fn(DownloadProgress) + Send + 'static,
) -> UpdatePrepareOutcome {
    if *cancel_rx.borrow() {
        return UpdatePrepareOutcome::Cancelled;
    }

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
    .await;
    let (target_exe, cache_root) = match preflight {
        Ok(Ok(pair)) => pair,
        Ok(Err(msg)) => return UpdatePrepareOutcome::Failed(msg),
        Err(e) => {
            return UpdatePrepareOutcome::Failed(
                t.update_error_other(&format!("preflight task failed: {e}")),
            );
        }
    };

    if *cancel_rx.borrow() {
        return UpdatePrepareOutcome::Cancelled;
    }

    let proxy = map_resolved_proxy_to_updater(&crate::storage::proxy::resolve_global_proxy());
    let client =
        match rustduck_updater::build_download_http_client_with_proxy(current_version, false, &proxy)
        {
            Ok(client) => client,
            Err(e) => {
                return UpdatePrepareOutcome::Failed(t.update_error_other(&format!("{e:#}")));
            }
        };

    let staged = match rustduck_updater::download_and_stage(
        &client,
        UPDATER_APP,
        update_version,
        artifact,
        &cache_root,
        cancel_rx.clone(),
        on_progress,
    )
    .await
    {
        Ok(staged) => staged,
        Err(DownloadError::Cancelled) => return UpdatePrepareOutcome::Cancelled,
        Err(e) => return UpdatePrepareOutcome::Failed(format_download_error(&e)),
    };

    if *cancel_rx.borrow() {
        let staging_dir = staged.staging_dir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staging_dir)).await;
        return UpdatePrepareOutcome::Cancelled;
    }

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
        return UpdatePrepareOutcome::Failed(msg);
    }

    if *cancel_rx.borrow() {
        let staging_dir = staged.staging_dir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staging_dir)).await;
        return UpdatePrepareOutcome::Cancelled;
    }

    UpdatePrepareOutcome::Prepared(PreparedUpdate {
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
    fn test_state_from_outcome_preserves_skipped_flag() {
        let update = sample_update(true);
        assert_eq!(
            state_from_outcome(CheckOutcome::UpdateAvailable {
                update: update.clone(),
                skipped: true,
            }),
            UpdateCheckState::UpdateAvailable {
                update: update.clone(),
                skipped: true,
            }
        );
        assert_eq!(
            state_from_outcome(CheckOutcome::UpdateAvailable {
                update: update.clone(),
                skipped: false,
            }),
            UpdateCheckState::UpdateAvailable {
                update,
                skipped: false,
            }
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
    fn test_install_state_is_busy_covers_downloading_ready_and_installing() {
        assert_eq!(progress_percent(0, 0), 0);
        assert_eq!(progress_percent(50, 200), 25);
        assert_eq!(progress_percent(300, 200), 100);
        assert_eq!(progress_percent(u64::MAX, u64::MAX), 100);

        assert!(!UpdateInstallState::Idle.is_busy());
        assert!(
            !UpdateInstallState::Failed {
                message: "boom".into(),
                release_url: Some(GITHUB_RELEASES_PAGE_URL.into()),
                kind: UpdateFailureKind::DownloadOrApply,
            }
            .is_busy()
        );
        assert!(
            !UpdateInstallState::Failed {
                message: "rolled back".into(),
                release_url: None,
                kind: UpdateFailureKind::PreviousRollback,
            }
            .is_busy()
        );
        assert!(
            UpdateInstallState::Downloading {
                version: "0.5.0".into(),
                downloaded: 100,
                total: 1000,
                bytes_per_sec: 512,
            }
            .is_busy()
        );
        assert!(
            UpdateInstallState::ReadyToInstall {
                version: "0.5.0".into(),
                active_transfers: 2,
            }
            .is_busy()
        );
        assert!(
            UpdateInstallState::Installing {
                version: "0.5.0".into(),
            }
            .is_busy()
        );
    }

    #[test]
    fn test_count_active_transfers_counts_only_queued_and_in_progress() {
        use crate::models::{TransferDirection, TransferStatus, TransferTask};
        use uuid::Uuid;

        let make_task = |status: TransferStatus| TransferTask {
            id: Uuid::new_v4(),
            file_name: "file.bin".into(),
            source_path: "/src/file.bin".into(),
            dest_path: "/dst/file.bin".into(),
            direction: TransferDirection::Download,
            total_bytes: 1024,
            transferred_bytes: 256,
            speed_bytes_per_sec: 0,
            status,
            can_pause_resume: true,
        };

        let tasks = vec![
            make_task(TransferStatus::Queued),
            make_task(TransferStatus::InProgress),
            make_task(TransferStatus::Paused),
            make_task(TransferStatus::Completed),
            make_task(TransferStatus::Failed("err".into())),
            make_task(TransferStatus::Cancelled),
            make_task(TransferStatus::InProgress),
        ];
        assert_eq!(count_active_transfers(&tasks), 3);
        assert_eq!(count_active_transfers(&[]), 0);
    }

    #[test]
    fn test_resolve_download_completion_action_respects_modal_visibility_and_transfers() {
        assert_eq!(
            resolve_download_completion_action(true, 0),
            DownloadCompletionAction::ApplyAndQuit
        );
        assert_eq!(
            resolve_download_completion_action(true, 2),
            DownloadCompletionAction::StageReadyToInstall {
                active_transfers: 2
            }
        );
        assert_eq!(
            resolve_download_completion_action(false, 0),
            DownloadCompletionAction::StageReadyToInstall {
                active_transfers: 0
            }
        );
        assert_eq!(
            resolve_download_completion_action(false, 1),
            DownloadCompletionAction::StageReadyToInstall {
                active_transfers: 1
            }
        );
    }

    #[test]
    fn test_take_or_cleanup_prepared_update_preserves_on_apply_and_removes_on_normal_drop() {
        let tmp = tempfile::tempdir().unwrap();

        let apply_staging = tmp.path().join("staging-apply");
        std::fs::create_dir_all(&apply_staging).unwrap();
        let apply_bin = apply_staging.join("staged-bin");
        std::fs::write(&apply_bin, b"binary").unwrap();
        let mut apply_slot = Some(PreparedUpdate {
            staged: StagedUpdate {
                staging_dir: apply_staging.clone(),
                binary_path: apply_bin,
            },
            target_exe: tmp.path().join("rustduck"),
            cache_root: tmp.path().to_path_buf(),
        });

        let taken = take_for_apply(&mut apply_slot);
        assert!(taken.is_some());
        assert!(apply_slot.is_none());
        assert!(apply_staging.exists());
        // Calling discard_staged_update after take_for_apply must be a no-op and preserve staging_dir
        assert!(!discard_staged_update(&mut apply_slot));
        assert!(apply_staging.exists());

        let drop_staging = tmp.path().join("staging-discard");
        std::fs::create_dir_all(&drop_staging).unwrap();
        let drop_bin = drop_staging.join("staged-bin");
        std::fs::write(&drop_bin, b"binary").unwrap();
        let mut drop_slot = Some(PreparedUpdate {
            staged: StagedUpdate {
                staging_dir: drop_staging.clone(),
                binary_path: drop_bin,
            },
            target_exe: tmp.path().join("rustduck"),
            cache_root: tmp.path().to_path_buf(),
        });

        assert!(discard_staged_update(&mut drop_slot));
        assert!(drop_slot.is_none());
        assert!(!drop_staging.exists());
    }

    #[test]
    fn test_is_current_download_generation_rejects_stale_callbacks() {
        assert!(is_current_download_generation(1, 1));
        assert!(!is_current_download_generation(2, 1));
        assert!(!is_current_download_generation(2, 0));
        assert!(is_current_download_generation(42, 42));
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
