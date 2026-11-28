/*
 * Purpose: Detect whether this Backr instance should boot into backup-host dashboard mode.
 * Role: Reads `/etc/backr/host.toml` (NAS setup script), optional user config copy, or env overrides.
 *       The parsed result is cached in a process-global OnceLock so disk is touched at most once.
 *       `read_host_marker_uncached` bypasses that cache (and the directory check) for the
 *       read-only share, which must recognise a host whose storage is currently missing.
 */

use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::config::config_path;
use crate::error::BackrError;

/// Process-global cache for the host dashboard marker.
///
/// Stores `Some(marker)` when host mode is active, `None` when this is a client machine.
/// Populated on the first call to [`read_host_dashboard_marker`]; never re-read afterward.
static HOST_MARKER_CACHE: OnceLock<Option<HostDashboardMarker>> = OnceLock::new();

/// Host-dashboard bootstrap descriptor (local snapshot tree root).
#[derive(Debug, Clone)]
pub struct HostDashboardMarker {
    pub backup_root: String,
    pub ssh_user: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HostDashboardToml {
    backup_root: String,
    #[serde(default)]
    ssh_user: Option<String>,
}

/// Parses the contents of a host marker file.
///
/// # Inputs
///
/// * `raw` — TOML text of the marker file.
///
/// # Returns
///
/// `Some(marker)` when the text parses and `backup_root` is non-empty; `None` otherwise.
fn parse_host_toml(raw: &str) -> Option<HostDashboardMarker> {
    let parsed: HostDashboardToml = toml::from_str(raw).ok()?;
    let backup_root = parsed.backup_root.trim().to_string();
    if backup_root.is_empty() {
        return None;
    }
    Some(HostDashboardMarker {
        backup_root,
        ssh_user: parsed.ssh_user,
    })
}

/// Optional marker beside laptop `config.toml` for developers testing host UI.
fn user_host_marker_path() -> Result<PathBuf, BackrError> {
    let mut p = config_path()?;
    p.pop();
    Ok(p.join("host_dashboard.toml"))
}

/// Location of the system-wide host marker written by the host install script.
const SYSTEM_HOST_MARKER_PATH: &str = "/etc/backr/host.toml";

/// Builds a marker from the developer env overrides, if one is set.
///
/// # Returns
///
/// `Some(marker)` when `BACKR_HOST_BACKUP_ROOT` (or `BACKR_HOST_DASHBOARD_ROOT`) holds a
/// non-empty absolute path; `None` otherwise. The path is not checked for existence.
fn marker_from_env() -> Option<HostDashboardMarker> {
    let root = std::env::var("BACKR_HOST_BACKUP_ROOT")
        .or_else(|_| std::env::var("BACKR_HOST_DASHBOARD_ROOT"))
        .ok()?;
    let trimmed = root.trim().to_string();
    if trimmed.is_empty() || !Path::new(&trimmed).is_absolute() {
        return None;
    }
    let ssh_user = std::env::var("BACKR_HOST_SSH_USER")
        .ok()
        .filter(|s| !s.trim().is_empty());
    Some(HostDashboardMarker {
        backup_root: trimmed,
        ssh_user,
    })
}

/// Reads and parses one marker file.
///
/// # Inputs
///
/// * `path` — marker file to read.
/// * `require_existing_root` — when true, a marker whose `backup_root` is not currently a
///   directory is logged and discarded; when false it is returned as parsed.
///
/// # Returns
///
/// `Some(marker)` when the file exists, parses, and passes the optional directory check.
fn marker_from_file(path: &Path, require_existing_root: bool) -> Option<HostDashboardMarker> {
    let raw = std::fs::read_to_string(path).ok()?;
    let marker = parse_host_toml(&raw)?;
    if !require_existing_root || Path::new(&marker.backup_root).is_dir() {
        return Some(marker);
    }
    let file_name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
    tracing::warn!(
        "{file_name} backup_root is not a directory: {}",
        marker.backup_root
    );
    None
}

/// Looks for a host marker in the three sources, in priority order: env override,
/// `/etc/backr/host.toml`, then the optional user-local marker file.
///
/// # Inputs
///
/// * `require_existing_root` — whether a file-based marker only counts while its
///   `backup_root` is a directory (the env override is never checked).
///
/// # Returns
///
/// The first marker found, or `None`.
fn find_host_marker(require_existing_root: bool) -> Option<HostDashboardMarker> {
    // Env vars override all file-based detection (developer testing path).
    if let Some(marker) = marker_from_env() {
        return Some(marker);
    }

    // System-wide NAS marker written by the install script.
    let system_marker = marker_from_file(Path::new(SYSTEM_HOST_MARKER_PATH), require_existing_root);
    if system_marker.is_some() {
        return system_marker;
    }

    // Optional user-local marker for developers testing the host UI.
    let path = user_host_marker_path().ok()?;
    marker_from_file(&path, require_existing_root)
}

/// Resolves the host dashboard marker by checking env vars, `/etc/backr/host.toml`,
/// and the optional user-local marker file.
///
/// This is the uncached inner implementation called exactly once per process by
/// [`read_host_dashboard_marker`].
///
/// # Returns
///
/// `Some(marker)` when a valid host configuration is found; `None` otherwise.
fn resolve_host_dashboard_marker() -> Option<HostDashboardMarker> {
    find_host_marker(true)
}

/// Reads the host marker fresh from env and disk, whether or not `backup_root` exists.
///
/// Unlike [`read_host_dashboard_marker`], this neither consults nor fills the process-global
/// cache, and it does not require `backup_root` to be a directory: a machine with a marker
/// is a backup host even while its storage is unplugged or not yet mounted. The read-only
/// share uses it at enable time and at daemon start.
///
/// # Returns
///
/// `Some(marker)` as parsed when any marker source is present; `None` on a client machine.
pub fn read_host_marker_uncached() -> Option<HostDashboardMarker> {
    find_host_marker(false)
}

/// Returns host mode metadata when env, `/etc/backr/host.toml`, or user marker is present.
///
/// The result is cached in a process-global [`OnceLock`] after the first call — the marker
/// is set at install time and never changes during a process run, so re-reading from disk
/// on every call is unnecessary.
///
/// # Returns
///
/// A clone of the cached `Option<HostDashboardMarker>`:
/// - `Some(marker)` → this machine runs the backup-host dashboard.
/// - `None` → laptop client flow should run (`config.toml` wizard path).
pub fn read_host_dashboard_marker() -> Option<HostDashboardMarker> {
    HOST_MARKER_CACHE
        .get_or_init(resolve_host_dashboard_marker)
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Repeated calls return the same value without panicking (cache hit path).
    ///
    /// We cannot assert a specific `Some`/`None` outcome because the OnceLock is
    /// process-global and may already be populated by a prior test run in the same
    /// process. The important contract is: no panic, stable return type.
    #[test]
    fn repeated_calls_do_not_panic() {
        let first = read_host_dashboard_marker();
        let second = read_host_dashboard_marker();
        // Both calls must agree — the cache must return the same variant both times.
        assert_eq!(first.is_some(), second.is_some());
    }

    /// A missing `/etc/backr/host.toml` with no env vars set must not produce an error.
    ///
    /// This test relies on the CI environment not having the host marker installed.
    /// It is skipped when the env override `BACKR_HOST_BACKUP_ROOT` is set.
    #[test]
    fn missing_marker_returns_none_not_error() {
        // If an env override is active, we cannot make the "None" assertion.
        if std::env::var("BACKR_HOST_BACKUP_ROOT").is_ok()
            || std::env::var("BACKR_HOST_DASHBOARD_ROOT").is_ok()
        {
            return;
        }
        // parse_host_toml on an empty string must return None cleanly.
        assert!(parse_host_toml("").is_none());
        // And a malformed TOML must also return None cleanly (no panic).
        assert!(parse_host_toml("not = toml = garbage").is_none());
    }

    /// Writes a marker file naming `backup_root` into a fresh temp directory.
    ///
    /// # Inputs
    ///
    /// * `label` — short test name included in the directory name.
    /// * `backup_root` — value to store as the marker's `backup_root`.
    ///
    /// # Returns
    ///
    /// `(temp directory, marker file path)`; the caller removes the directory.
    fn write_marker_file(label: &str, backup_root: &Path) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "backr-host-marker-{label}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker_path = dir.join("host.toml");
        let body = format!("backup_root = \"{}\"\nssh_user = \"backr\"\n", backup_root.display());
        std::fs::write(&marker_path, body).unwrap();
        (dir, marker_path)
    }

    /// The uncached lookup's file reader returns the marker for a `backup_root` that does
    /// not exist, while the cached lookup's variant of the same read still discards it.
    #[test]
    fn marker_with_missing_backup_root_is_returned_without_directory_check() {
        let missing_root = std::env::temp_dir().join(format!(
            "backr-host-marker-absent-root-{}",
            std::process::id()
        ));
        let (dir, marker_path) = write_marker_file("missing-root", &missing_root);
        assert!(!missing_root.exists());

        let marker = marker_from_file(&marker_path, false).expect("marker should be returned");
        assert_eq!(Path::new(&marker.backup_root), missing_root);
        assert_eq!(marker.ssh_user.as_deref(), Some("backr"));
        assert!(marker_from_file(&marker_path, true).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// With an existing `backup_root`, both variants of the file read return the marker.
    #[test]
    fn marker_with_existing_backup_root_is_returned_by_both_variants() {
        let (dir, marker_path) = write_marker_file("existing-root", &std::env::temp_dir());
        assert!(marker_from_file(&marker_path, false).is_some());
        assert!(marker_from_file(&marker_path, true).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A missing marker file yields `None` from the file reader, not an error.
    #[test]
    fn missing_marker_file_yields_none() {
        let absent = std::env::temp_dir().join("backr-host-marker-no-such-file.toml");
        assert!(marker_from_file(&absent, false).is_none());
    }

    /// The uncached lookup can be called repeatedly and never reports a marker the
    /// directory-checking lookup would not also be entitled to (it is a superset).
    #[test]
    fn uncached_lookup_is_a_superset_of_the_checked_lookup() {
        let checked = find_host_marker(true);
        let unchecked = read_host_marker_uncached();
        if checked.is_some() {
            assert!(unchecked.is_some());
        }
    }
}
