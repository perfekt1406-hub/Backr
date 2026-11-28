/*
 * Purpose: Persisted settings of the host's read-only share (`~/.config/backr/host_share.toml`).
 * Role: Typed load/save for the toggle, the port, the mount-point record, and the dashboard
 *       notice flag. Kept in its own user-writable file because `/etc/backr/host.toml` is
 *       root-owned and process-cached, and because a host must not grow a client `config.toml`.
 *       The path-taking functions are the real implementation (tests and the daemon controller
 *       inject a path); the argument-free wrappers only add the default location.
 */

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::config_path;
use crate::error::BackrError;

/// Port the share listens on unless `host_share.toml` overrides it (spells BACKR on a keypad).
pub const DEFAULT_READ_SHARE_PORT: u16 = 22257;

/// File name of the settings file inside the Backr config directory.
const SETTINGS_FILE_NAME: &str = "host_share.toml";

/// Serde default for [`ReadShareSettings::port`].
///
/// # Returns
///
/// [`DEFAULT_READ_SHARE_PORT`].
fn default_port() -> u16 {
    DEFAULT_READ_SHARE_PORT
}

/// Contents of `host_share.toml`.
///
/// Every field carries a serde default so a file written by an older build, or one holding
/// only some of the keys, still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadShareSettings {
    /// Whether the share should be serving. Off until someone switches it on.
    #[serde(default)]
    pub enabled: bool,
    /// TCP port to listen on.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Whether `backup_root` was a mount point when the share was switched on; if so, the
    /// share treats a later missing mount as "storage not available".
    #[serde(default)]
    pub root_was_mount_point: bool,
    /// Whether the one-time dashboard notice pointing at the toggle has been dismissed.
    #[serde(default)]
    pub notice_dismissed: bool,
}

impl Default for ReadShareSettings {
    /// Returns the settings of a host that has never touched the share: off, default port.
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_READ_SHARE_PORT,
            root_was_mount_point: false,
            notice_dismissed: false,
        }
    }
}

/// Result of loading the settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedReadShareSettings {
    /// The settings to use: the file's contents, or defaults when it is missing or unreadable.
    pub settings: ReadShareSettings,
    /// True when the file exists but could not be read or parsed, so `settings` are defaults.
    /// Status reports this so a broken file is visible instead of silently reading as "off".
    pub unreadable: bool,
}

impl LoadedReadShareSettings {
    /// Builds the "no usable file" result with default settings.
    ///
    /// # Inputs
    ///
    /// * `unreadable` — false for a missing file, true for one that exists but is broken.
    ///
    /// # Returns
    ///
    /// Default settings tagged with the given flag.
    fn defaults(unreadable: bool) -> Self {
        Self {
            settings: ReadShareSettings::default(),
            unreadable,
        }
    }
}

/// Returns the default location of the settings file.
///
/// # Returns
///
/// `host_share.toml` beside the client `config.toml`, typically
/// `~/.config/backr/host_share.toml`; `Err` when the user config directory cannot be resolved.
pub fn read_share_settings_path() -> Result<PathBuf, BackrError> {
    // config_path(): absolute path of `config.toml` in the Backr config directory.
    let config_file = config_path()?;
    Ok(config_file.with_file_name(SETTINGS_FILE_NAME))
}

/// Loads the settings from `path`.
///
/// Never fails: the share must come up in a defined state whatever is on disk.
///
/// # Inputs
///
/// * `path` — location of the settings file.
///
/// # Returns
///
/// * file missing → defaults, `unreadable = false`;
/// * file read and parsed → its contents, `unreadable = false`;
/// * file present but unreadable or not valid TOML → defaults, `unreadable = true`.
pub fn load_read_share_settings_from(path: &Path) -> LoadedReadShareSettings {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LoadedReadShareSettings::defaults(false);
        }
        Err(err) => {
            tracing::warn!("read-share settings at {} could not be read: {err}", path.display());
            return LoadedReadShareSettings::defaults(true);
        }
    };
    match toml::from_str::<ReadShareSettings>(&raw) {
        Ok(settings) => LoadedReadShareSettings {
            settings,
            unreadable: false,
        },
        Err(err) => {
            tracing::warn!("read-share settings at {} could not be parsed: {err}", path.display());
            LoadedReadShareSettings::defaults(true)
        }
    }
}

/// Writes the settings to `path` atomically (temporary file in the same directory, then rename).
///
/// The parent directory must already exist; [`save_read_share_settings`] creates it for the
/// default location.
///
/// # Inputs
///
/// * `path` — location of the settings file.
/// * `settings` — complete settings to persist.
///
/// # Returns
///
/// `Ok(())` once the rename has succeeded; `Err` on serialization or I/O failure, in which
/// case the previous file (if any) is left untouched.
pub fn save_read_share_settings_to(
    path: &Path,
    settings: &ReadShareSettings,
) -> Result<(), BackrError> {
    let serialized = toml::to_string_pretty(settings)?;
    // Same-directory temp file so the rename below never crosses a filesystem boundary.
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, serialized).map_err(BackrError::Io)?;
    std::fs::rename(&tmp, path).map_err(BackrError::Io)?;
    Ok(())
}

/// Loads the settings from the default location.
///
/// # Returns
///
/// The loaded settings (see [`load_read_share_settings_from`]); `Err` only when the user
/// config directory cannot be resolved.
pub fn load_read_share_settings() -> Result<LoadedReadShareSettings, BackrError> {
    let path = read_share_settings_path()?;
    Ok(load_read_share_settings_from(&path))
}

/// Saves the settings to the default location, creating the Backr config directory if needed.
///
/// # Inputs
///
/// * `settings` — complete settings to persist.
///
/// # Returns
///
/// `Ok(())` on success; `Err` when the directory cannot be resolved or created, or the
/// write fails.
pub fn save_read_share_settings(settings: &ReadShareSettings) -> Result<(), BackrError> {
    let path = read_share_settings_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(BackrError::Io)?;
    }
    save_read_share_settings_to(&path, settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Counter that keeps temp directory names unique within one test process.
    static TEMP_DIR_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Creates a fresh, empty temp directory for one test.
    ///
    /// # Inputs
    ///
    /// * `label` — short test name included in the directory name.
    ///
    /// # Returns
    ///
    /// Path of the created directory (the caller removes it).
    fn make_temp_dir(label: &str) -> PathBuf {
        let unique = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "backr-share-settings-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A missing settings file loads as disabled on port 22257, and is not flagged unreadable.
    #[test]
    fn missing_file_loads_defaults() {
        let dir = make_temp_dir("missing");
        let loaded = load_read_share_settings_from(&dir.join("host_share.toml"));
        assert!(!loaded.settings.enabled);
        assert_eq!(loaded.settings.port, 22257);
        assert!(!loaded.settings.root_was_mount_point);
        assert!(!loaded.settings.notice_dismissed);
        assert!(!loaded.unreadable);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Saving then loading returns the same settings, including a custom port.
    #[test]
    fn save_then_load_round_trips() {
        let dir = make_temp_dir("roundtrip");
        let path = dir.join("host_share.toml");
        let settings = ReadShareSettings {
            enabled: true,
            port: 8123,
            root_was_mount_point: true,
            notice_dismissed: true,
        };
        save_read_share_settings_to(&path, &settings).unwrap();
        let loaded = load_read_share_settings_from(&path);
        assert_eq!(loaded.settings, settings);
        assert!(!loaded.unreadable);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Saving leaves no temporary file behind and replaces an earlier file.
    #[test]
    fn save_replaces_existing_file_and_cleans_up() {
        let dir = make_temp_dir("replace");
        let path = dir.join("host_share.toml");
        let mut settings = ReadShareSettings {
            enabled: true,
            ..ReadShareSettings::default()
        };
        save_read_share_settings_to(&path, &settings).unwrap();
        settings.enabled = false;
        save_read_share_settings_to(&path, &settings).unwrap();
        assert!(!load_read_share_settings_from(&path).settings.enabled);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("host_share.toml")]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A file holding only `enabled = true` loads with every other field at its default.
    #[test]
    fn partial_file_fills_in_defaults() {
        let dir = make_temp_dir("partial");
        let path = dir.join("host_share.toml");
        std::fs::write(&path, "enabled = true\n").unwrap();
        let loaded = load_read_share_settings_from(&path);
        assert!(loaded.settings.enabled);
        assert_eq!(loaded.settings.port, DEFAULT_READ_SHARE_PORT);
        assert!(!loaded.settings.root_was_mount_point);
        assert!(!loaded.settings.notice_dismissed);
        assert!(!loaded.unreadable);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Malformed TOML loads as defaults with the unreadable flag set.
    #[test]
    fn malformed_file_loads_defaults_and_is_flagged() {
        let dir = make_temp_dir("malformed");
        let path = dir.join("host_share.toml");
        std::fs::write(&path, "enabled = = true ???").unwrap();
        let loaded = load_read_share_settings_from(&path);
        assert_eq!(loaded.settings, ReadShareSettings::default());
        assert!(loaded.unreadable);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A value of the wrong type (port out of range) is also reported as unreadable.
    #[test]
    fn wrong_typed_value_is_flagged_unreadable() {
        let dir = make_temp_dir("wrongtype");
        let path = dir.join("host_share.toml");
        std::fs::write(&path, "enabled = true\nport = 700000\n").unwrap();
        let loaded = load_read_share_settings_from(&path);
        assert_eq!(loaded.settings, ReadShareSettings::default());
        assert!(loaded.unreadable);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Saving into a directory that does not exist is an error, not a silent no-op.
    #[test]
    fn save_into_missing_directory_fails() {
        let dir = make_temp_dir("nodir");
        let path = dir.join("absent").join("host_share.toml");
        let result = save_read_share_settings_to(&path, &ReadShareSettings::default());
        assert!(matches!(result, Err(BackrError::Io(_))));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The default location is `host_share.toml` in the same directory as `config.toml`.
    #[test]
    fn default_path_sits_beside_config_toml() {
        let settings_path = read_share_settings_path().unwrap();
        let config_file = config_path().unwrap();
        assert_eq!(settings_path.parent(), config_file.parent());
        assert_eq!(settings_path.file_name().unwrap(), "host_share.toml");
    }
}
