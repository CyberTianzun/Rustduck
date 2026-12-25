//! macOS `.app` bundle self-update support.
//!
//! On macOS the signed unit is the whole `.app` bundle (executable, `Info.plist`, code
//! signature seal and stapled notarization ticket), so updates replace the entire bundle
//! instead of a single binary:
//!
//! 1. The release ships `<app>-v<version>-<arch>-apple-darwin.zip`, produced with
//!    `ditto -c -k --keepParent` from the notarized + stapled bundle. Its SHA-256 is pinned by
//!    the Ed25519-signed manifest.
//! 2. [`extract_app_bundle`] validates every zip entry, then extracts with `ditto`.
//! 3. [`verify_staged_bundle`] requires the staged bundle to carry a valid Developer ID
//!    signature from [`EXPECTED_TEAM_ID`] with the same bundle identifier as the running app.
//! 4. The staged bundle's own executable runs as the `--apply-update` helper: it waits for the
//!    running app to exit, copies the staged bundle next to the installed one, swaps them with
//!    two renames (rolling back on failure) and relaunches through LaunchServices.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::DownloadError;

/// Apple Developer Team ID that must have signed every staged update bundle (ECLOSION LLC).
pub const EXPECTED_TEAM_ID: &str = "NJDF9K3F69";

/// Bundle directory name the release zip is expected to contain for the given manifest entry.
pub fn is_app_bundle_name(binary_path: &str) -> bool {
    binary_path.ends_with(".app") && !binary_path.contains('/')
}

const PARENT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const PID_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MACOSX_METADATA_DIR: &str = "__MACOSX";

/// Returns the enclosing `X.app` directory when `exe` lives at `X.app/Contents/MacOS/<exe>`.
pub fn bundle_root_for_exe(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos_dir.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    let name = bundle.file_name()?.to_str()?;
    name.ends_with(".app").then(|| bundle.to_path_buf())
}

/// Gatekeeper App Translocation runs quarantined apps from a randomized read-only mount; the
/// real install location is unknown there, so self-update must ask the user to move the app.
pub fn is_translocated(path: &Path) -> bool {
    path.to_string_lossy().contains("/AppTranslocation/")
}

fn sibling_path(bundle: &Path, suffix: &str) -> anyhow::Result<PathBuf> {
    let parent = bundle
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .with_context(|| format!("bundle {} has no parent directory", bundle.display()))?;
    let name = bundle
        .file_name()
        .filter(|n| !n.is_empty())
        .with_context(|| format!("bundle {} has no file name", bundle.display()))?;
    let mut hidden = OsString::from(".");
    hidden.push(name);
    hidden.push(suffix);
    Ok(parent.join(hidden))
}

/// Hidden sibling holding the previous bundle while the swap is in progress.
pub fn backup_bundle_path(bundle: &Path) -> anyhow::Result<PathBuf> {
    sibling_path(bundle, ".update-bak")
}

/// Hidden sibling the staged bundle is copied to before being renamed into place.
pub fn temp_new_bundle_path(bundle: &Path) -> anyhow::Result<PathBuf> {
    sibling_path(bundle, ".update-new")
}

/// macOS variant of [`crate::preflight_writable`]: `target_exe` must live inside a `.app`
/// bundle that is not translocated, and the bundle's parent directory must be writable.
/// Returns the canonical executable path.
pub fn preflight_bundle_writable(target_exe: &Path) -> Result<PathBuf, DownloadError> {
    let canonical =
        std::fs::canonicalize(target_exe).map_err(|source| DownloadError::NotWritable {
            path: target_exe.to_path_buf(),
            source,
        })?;
    let bundle = bundle_root_for_exe(&canonical).ok_or_else(|| DownloadError::NotInAppBundle {
        path: canonical.clone(),
    })?;
    if is_translocated(&bundle) {
        return Err(DownloadError::AppTranslocated { path: bundle });
    }
    let parent = bundle
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| DownloadError::NotWritable {
            path: bundle.clone(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "app bundle has no parent directory",
            ),
        })?;
    let probe = parent.join(format!(
        ".rustduck-write-probe-{}-{:016x}.tmp",
        std::process::id(),
        crate::download::random_u64()
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            std::fs::remove_file(&probe).map_err(|source| DownloadError::NotWritable {
                path: probe,
                source,
            })?;
        }
        Err(source) => {
            return Err(DownloadError::NotWritable {
                path: parent.to_path_buf(),
                source,
            });
        }
    }
    Ok(canonical)
}

/// Validates every entry of the bundle zip at `archive_path` (only `<app_name>/…` and ditto's
/// `__MACOSX/…` metadata, no traversal, no symlinks, bounded total size), extracts it into
/// `dest_dir` with `/usr/bin/ditto`, and returns the extracted bundle path.
pub fn extract_app_bundle(
    archive_path: &Path,
    app_name: &str,
    dest_dir: &Path,
    max_total_bytes: u64,
) -> Result<PathBuf, DownloadError> {
    if !is_app_bundle_name(app_name) {
        return Err(DownloadError::UnsafeArchivePath(app_name.to_owned()));
    }
    validate_bundle_zip(archive_path, app_name, max_total_bytes)?;

    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("failed to create {}", dest_dir.display()))?;
    let output = Command::new("/usr/bin/ditto")
        .arg("-x")
        .arg("-k")
        .arg(archive_path)
        .arg(dest_dir)
        .output()
        .context("failed to run /usr/bin/ditto")?;
    if !output.status.success() {
        return Err(DownloadError::Other(anyhow::anyhow!(
            "ditto failed to extract update bundle: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let _ = std::fs::remove_dir_all(dest_dir.join(MACOSX_METADATA_DIR));

    let bundle = dest_dir.join(app_name);
    let meta = std::fs::symlink_metadata(&bundle)
        .map_err(|_| DownloadError::BinaryNotFound(app_name.to_owned()))?;
    if !meta.is_dir() {
        return Err(DownloadError::UnsafeArchivePath(app_name.to_owned()));
    }
    Ok(bundle)
}

fn validate_bundle_zip(
    archive_path: &Path,
    app_name: &str,
    max_total_bytes: u64,
) -> Result<(), DownloadError> {
    let file = std::fs::File::open(archive_path)
        .with_context(|| format!("failed to open zip archive {}", archive_path.display()))?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))
        .with_context(|| format!("failed to parse zip archive {}", archive_path.display()))?;

    let bundle_prefix = format!("{app_name}/");
    let mut total: u64 = 0;
    let mut saw_bundle = false;
    for idx in 0..archive.len() {
        let entry = archive
            .by_index_raw(idx)
            .with_context(|| format!("failed to read zip entry #{idx}"))?;
        let name = entry.name().to_owned();
        let unsafe_entry = || DownloadError::UnsafeArchivePath(name.clone());

        if entry.is_symlink() || entry.encrypted() || entry.enclosed_name().is_none() {
            return Err(unsafe_entry());
        }
        if name.is_empty() || name.starts_with('/') || name.contains(['\\', '\0']) {
            return Err(unsafe_entry());
        }
        let trimmed = name.strip_suffix('/').unwrap_or(&name);
        if trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(unsafe_entry());
        }
        let in_bundle = trimmed == app_name || name.starts_with(&bundle_prefix);
        let in_metadata =
            trimmed == MACOSX_METADATA_DIR || name.starts_with(&format!("{MACOSX_METADATA_DIR}/"));
        if !in_bundle && !in_metadata {
            return Err(unsafe_entry());
        }
        saw_bundle |= in_bundle;
        total = total.saturating_add(entry.size());
        if total > max_total_bytes {
            return Err(DownloadError::SizeMismatch {
                expected: max_total_bytes,
                actual: total,
            });
        }
    }
    if !saw_bundle {
        return Err(DownloadError::BinaryNotFound(app_name.to_owned()));
    }
    Ok(())
}

fn bundle_identifier(bundle: &Path) -> anyhow::Result<String> {
    let plist = bundle.join("Contents/Info.plist");
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(&plist)
        .output()
        .context("failed to run /usr/bin/plutil")?;
    anyhow::ensure!(
        output.status.success(),
        "failed to read CFBundleIdentifier from {}: {}",
        plist.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let id = String::from_utf8(output.stdout)
        .context("CFBundleIdentifier is not UTF-8")?
        .trim()
        .to_owned();
    anyhow::ensure!(
        !id.is_empty() && !id.contains('"'),
        "invalid CFBundleIdentifier in {}",
        plist.display()
    );
    Ok(id)
}

/// Code signing requirement a staged update must satisfy: Developer ID Application certificate
/// chained to Apple, issued to [`EXPECTED_TEAM_ID`], with the given bundle identifier.
pub fn developer_id_requirement(bundle_id: &str) -> String {
    format!(
        "identifier \"{bundle_id}\" and anchor apple generic \
         and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
         and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
         and certificate leaf[subject.OU] = \"{EXPECTED_TEAM_ID}\""
    )
}

/// Verifies `staged_bundle` is a correctly sealed Developer ID bundle from
/// [`EXPECTED_TEAM_ID`] whose bundle identifier matches `current_bundle` and that contains an
/// executable named `exe_name`.
pub fn verify_staged_bundle(
    staged_bundle: &Path,
    current_bundle: &Path,
    exe_name: &std::ffi::OsStr,
) -> anyhow::Result<()> {
    let current_id = bundle_identifier(current_bundle)?;
    let staged_id = bundle_identifier(staged_bundle)?;
    anyhow::ensure!(
        staged_id == current_id,
        "update bundle identifier {staged_id} does not match installed app {current_id}"
    );
    let staged_exe = staged_bundle.join("Contents/MacOS").join(exe_name);
    anyhow::ensure!(
        staged_exe.is_file(),
        "update bundle is missing executable {}",
        staged_exe.display()
    );

    let requirement = developer_id_requirement(&staged_id);
    let output = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(format!("-R={requirement}"))
        .arg(staged_bundle)
        .output()
        .context("failed to run /usr/bin/codesign")?;
    anyhow::ensure!(
        output.status.success(),
        "update bundle code signature is invalid or not signed by team {EXPECTED_TEAM_ID}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Polls until `pid` no longer exists (or [`PARENT_WAIT_TIMEOUT`] elapses).
pub fn wait_for_pid_exit(pid: u32) -> anyhow::Result<()> {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return Ok(());
    };
    let deadline = Instant::now() + PARENT_WAIT_TIMEOUT;
    loop {
        // SAFETY: signal 0 performs only an existence/permission check on `raw_pid`.
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("timed out after 30s waiting for parent process {pid} to exit");
        }
        std::thread::sleep(PID_POLL_INTERVAL);
    }
}

fn ditto_copy(source: &Path, dest: &Path) -> anyhow::Result<()> {
    let output = Command::new("/usr/bin/ditto")
        .arg(source)
        .arg(dest)
        .output()
        .context("failed to run /usr/bin/ditto")?;
    anyhow::ensure!(
        output.status.success(),
        "ditto failed to copy {} to {}: {}",
        source.display(),
        dest.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Outcome of a failed bundle swap; `can_relaunch` is true when an app bundle is still
/// present at the target path.
pub struct BundleSwapFailure {
    pub err: anyhow::Error,
    pub can_relaunch: bool,
}

/// Replaces `target_bundle` with a copy of `source_bundle`, keeping the previous bundle at
/// `backup_bundle` until the new one is in place and restoring it if the final rename fails.
pub fn swap_bundle(
    target_bundle: &Path,
    source_bundle: &Path,
    backup_bundle: &Path,
) -> Result<(), BundleSwapFailure> {
    let fail = |err: anyhow::Error| BundleSwapFailure {
        err,
        can_relaunch: target_bundle.exists(),
    };
    if target_bundle == backup_bundle {
        return Err(fail(anyhow::anyhow!(
            "target and backup bundle paths must be distinct: {}",
            target_bundle.display()
        )));
    }
    let temp_new = temp_new_bundle_path(target_bundle).map_err(fail)?;

    remove_path(&temp_new)
        .with_context(|| format!("failed to remove stale {}", temp_new.display()))
        .map_err(fail)?;
    if let Err(err) = ditto_copy(source_bundle, &temp_new) {
        let _ = remove_path(&temp_new);
        return Err(fail(err));
    }
    if let Err(err) = remove_path(backup_bundle)
        .with_context(|| format!("failed to remove stale backup {}", backup_bundle.display()))
    {
        let _ = remove_path(&temp_new);
        return Err(fail(err));
    }
    if let Err(err) = std::fs::rename(target_bundle, backup_bundle) {
        let _ = remove_path(&temp_new);
        return Err(fail(anyhow::Error::new(err).context(format!(
            "failed to move {} aside to {}",
            target_bundle.display(),
            backup_bundle.display()
        ))));
    }
    if let Err(swap_err) = std::fs::rename(&temp_new, target_bundle) {
        let _ = remove_path(&temp_new);
        return match std::fs::rename(backup_bundle, target_bundle) {
            Ok(()) => Err(BundleSwapFailure {
                err: anyhow::Error::new(swap_err).context(format!(
                    "failed to move updated bundle into {}; restored the previous version",
                    target_bundle.display()
                )),
                can_relaunch: true,
            }),
            Err(rb_err) => Err(BundleSwapFailure {
                err: anyhow::anyhow!(
                    "failed to move updated bundle into {}: {swap_err}; restoring {} also failed: {rb_err}",
                    target_bundle.display(),
                    backup_bundle.display()
                ),
                can_relaunch: false,
            }),
        };
    }
    // The old bundle is no longer needed; startup cleanup retries if this fails.
    let _ = remove_path(backup_bundle);
    Ok(())
}

/// Relaunches the bundle through LaunchServices so it starts as a normal GUI app.
pub fn relaunch_bundle(bundle: &Path) -> anyhow::Result<()> {
    let status = Command::new("/usr/bin/open")
        .arg(bundle)
        .status()
        .context("failed to run /usr/bin/open")?;
    anyhow::ensure!(
        status.success(),
        "open {} exited with {status}",
        bundle.display()
    );
    Ok(())
}

/// Spawns `program` detached from the current process group with null stdio.
pub fn spawn_detached(program: &Path, args: &[OsString]) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("failed to spawn {}", program.display()))?;
    drop(child);
    Ok(())
}

/// Removes leftover `.update-bak` / `.update-new` siblings of the bundle containing `exe`.
pub fn cleanup_bundle_leftovers(exe: &Path) {
    let canonical = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    if let Some(bundle) = bundle_root_for_exe(&canonical) {
        if let Ok(backup) = backup_bundle_path(&bundle) {
            let _ = remove_path(&backup);
        }
        if let Ok(temp_new) = temp_new_bundle_path(&bundle) {
            let _ = remove_path(&temp_new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_root_detection_and_hidden_siblings() {
        let exe = Path::new("/Applications/Rustduck.app/Contents/MacOS/rustduck");
        assert_eq!(
            bundle_root_for_exe(exe).as_deref(),
            Some(Path::new("/Applications/Rustduck.app"))
        );
        assert!(bundle_root_for_exe(Path::new("/usr/local/bin/rustduck")).is_none());
        assert!(bundle_root_for_exe(Path::new("/tmp/Foo/Contents/MacOS/foo")).is_none());
        assert_eq!(
            backup_bundle_path(Path::new("/Applications/Rustduck.app")).unwrap(),
            Path::new("/Applications/.Rustduck.app.update-bak")
        );
        assert_eq!(
            temp_new_bundle_path(Path::new("/Applications/Rustduck.app")).unwrap(),
            Path::new("/Applications/.Rustduck.app.update-new")
        );
        assert!(is_translocated(Path::new(
            "/private/var/folders/x/AppTranslocation/ABC/d/Rustduck.app"
        )));
        assert!(is_app_bundle_name("Rustduck Preview.app"));
        assert!(!is_app_bundle_name("x/Rustduck.app"));
        assert!(!is_app_bundle_name("rustduck"));
    }

    fn make_bundle(root: &Path, name: &str, version: &str) -> PathBuf {
        let bundle = root.join(name);
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/app"), version).unwrap();
        bundle
    }

    #[test]
    fn zip_roundtrip_extracts_bundle_and_rejects_foreign_entries() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = make_bundle(dir.path(), "Demo.app", "v2");
        let zip_path = dir.path().join("demo.zip");
        let status = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&bundle)
            .arg(&zip_path)
            .status()
            .unwrap();
        assert!(status.success());

        let out = dir.path().join("out");
        let extracted = extract_app_bundle(&zip_path, "Demo.app", &out, 1 << 20).unwrap();
        assert_eq!(
            std::fs::read_to_string(extracted.join("Contents/MacOS/app")).unwrap(),
            "v2"
        );

        // Wrong expected name: archive content lies outside the allowed prefix.
        let err = extract_app_bundle(&zip_path, "Other.app", &dir.path().join("o2"), 1 << 20)
            .unwrap_err();
        assert!(matches!(err, DownloadError::UnsafeArchivePath(_)));

        // Size cap enforced before extraction.
        let err = extract_app_bundle(&zip_path, "Demo.app", &dir.path().join("o3"), 1).unwrap_err();
        assert!(matches!(err, DownloadError::SizeMismatch { .. }));
    }

    #[test]
    fn swap_bundle_replaces_and_cleans_backup() {
        let dir = tempfile::tempdir().unwrap();
        let installed = make_bundle(dir.path(), "Demo.app", "v1");
        let staged_root = dir.path().join("staged");
        let staged = make_bundle(&staged_root, "Demo.app", "v2");
        let backup = backup_bundle_path(&installed).unwrap();

        swap_bundle(&installed, &staged, &backup)
            .map_err(|f| f.err)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/MacOS/app")).unwrap(),
            "v2"
        );
        assert!(!backup.exists());
        assert!(!temp_new_bundle_path(&installed).unwrap().exists());
        // Staged source stays intact (the helper may still be running from it).
        assert!(staged.join("Contents/MacOS/app").is_file());
    }

    #[test]
    fn swap_bundle_failure_keeps_installed_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let installed = make_bundle(dir.path(), "Demo.app", "v1");
        let backup = backup_bundle_path(&installed).unwrap();
        let failure = swap_bundle(&installed, &dir.path().join("missing.app"), &backup)
            .expect_err("missing source must fail");
        assert!(failure.can_relaunch);
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/MacOS/app")).unwrap(),
            "v1"
        );
    }

    #[test]
    fn unsigned_bundle_fails_verification() {
        let dir = tempfile::tempdir().unwrap();
        let installed = make_bundle(dir.path(), "Demo.app", "v1");
        let staged = make_bundle(&dir.path().join("s"), "Demo.app", "v2");
        for b in [&installed, &staged] {
            std::fs::write(
                b.join("Contents/Info.plist"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>ai.eclosion.test</string><key>CFBundleExecutable</key><string>app</string></dict></plist>"#,
            )
            .unwrap();
        }
        let err = verify_staged_bundle(&staged, &installed, std::ffi::OsStr::new("app"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("code signature"), "{err}");
        assert!(
            developer_id_requirement("ai.eclosion.test").contains("subject.OU] = \"NJDF9K3F69\"")
        );
    }

    #[test]
    fn wait_for_exited_pid_returns() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        wait_for_pid_exit(pid).unwrap();
    }

    #[test]
    fn preflight_bundle_writable_reports_not_in_app_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let loose = dir.path().join("rustduck");
        std::fs::write(&loose, b"exe").unwrap();
        let err = preflight_bundle_writable(&loose).unwrap_err();
        assert!(matches!(err, DownloadError::NotInAppBundle { .. }), "{err:?}");

        let translocated_exe = dir
            .path()
            .join("AppTranslocation/ABC/d/Demo.app/Contents/MacOS/app");
        std::fs::create_dir_all(translocated_exe.parent().unwrap()).unwrap();
        std::fs::write(&translocated_exe, b"exe").unwrap();
        let bundle = bundle_root_for_exe(&translocated_exe).unwrap();
        assert!(is_translocated(&bundle));
        let err = preflight_bundle_writable(&translocated_exe).unwrap_err();
        assert!(
            matches!(err, DownloadError::AppTranslocated { .. }),
            "{err:?}"
        );
    }
}
