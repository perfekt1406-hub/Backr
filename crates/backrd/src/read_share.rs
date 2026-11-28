/*
 * read_share.rs — daemon-side controller for the opt-in, read-only backup share.
 *
 * Owns the (optional) running `backr_core::read_share` server and the last start error,
 * behind ONE `std::sync::Mutex` that covers start, stop, and the `host_share.toml` write
 * (KTD14), so two concurrent toggles can never leave the settings file and the open port
 * disagreeing. All work is blocking; IPC handlers run it through `spawn_blocking`.
 *
 * Everything environment-specific (settings path, backup root, mount-point probe, server
 * limits) arrives in a `ReadShareContext`, so tests drive the controller against a temp
 * directory and an ephemeral port without touching the real config directory or
 * `/etc/backr/host.toml`. Production handlers build the context fresh on every call
 * (KTD11), because the host marker may appear or change while the daemon runs.
 *
 * Errors reuse existing kinds (KTD16): a machine with no host marker yields
 * `BackrError::Msg` (mapped to `InvalidInput`), a bind failure yields `BackrError::Io`.
 */

use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use backr_core::error::BackrError;
use backr_core::host_config::read_host_marker_uncached;
use backr_core::read_share::{
    load_read_share_settings_from, read_share_settings_path, save_read_share_settings_to,
    start_read_share_server, ReadShareServerConfig, ReadShareServerHandle, ReadShareSettings,
    ReadShareState, ReadShareStatus, StorageCheck,
};

/// Decides whether a directory is the root of a mounted filesystem. Injected so tests can
/// fake a mount that appears or vanishes.
pub type MountProbe = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Everything environment-specific the controller needs for one operation.
pub struct ReadShareContext {
    /// Location of `host_share.toml`.
    pub settings_path: PathBuf,
    /// The host's `backup_root`; `None` means this machine is not a backup host.
    pub backup_root: Option<PathBuf>,
    /// Mount-point check used at enable time and on every request's storage check.
    pub mount_probe: MountProbe,
    /// Connection caps and deadlines handed to the server.
    pub server_config: ReadShareServerConfig,
}

impl ReadShareContext {
    /// Builds a context from explicit values, with the real mount probe and production limits.
    ///
    /// # Inputs
    ///
    /// * `settings_path` — location of `host_share.toml`.
    /// * `backup_root` — the host's backup root, or `None` on a non-host machine.
    ///
    /// # Returns
    ///
    /// A context using [`is_mount_point`] and `ReadShareServerConfig::default()`.
    pub fn new(settings_path: PathBuf, backup_root: Option<PathBuf>) -> Self {
        Self {
            settings_path,
            backup_root,
            mount_probe: Arc::new(is_mount_point),
            server_config: ReadShareServerConfig::default(),
        }
    }

    /// Builds the real context: the default settings path and a freshly read host marker.
    ///
    /// # Returns
    ///
    /// The context; `Err` only when the user config directory cannot be resolved. A machine
    /// without a host marker gets `backup_root = None`.
    pub fn production() -> Result<Self, BackrError> {
        // read_share_settings_path(): `~/.config/backr/host_share.toml` (honours XDG_CONFIG_HOME).
        let settings_path = read_share_settings_path()?;
        // read_host_marker_uncached(): parses env / host.toml without the OnceLock cache or
        // the "directory must exist" check, so a host with missing storage is still a host.
        let backup_root = read_host_marker_uncached().map(|m| PathBuf::from(m.backup_root));
        Ok(Self::new(settings_path, backup_root))
    }
}

/// A running server together with the storage check it was started with.
struct Serving {
    /// The running server; dropping it stops the server.
    handle: ReadShareServerHandle,
    /// The same check the server consults per request, reused for status reporting.
    storage: StorageCheck,
}

/// State guarded by the controller's single mutex.
#[derive(Default)]
struct Inner {
    /// The running server, if any.
    serving: Option<Serving>,
    /// Text of the most recent start failure.
    last_error: Option<String>,
}

/// Owns the read-share server's lifecycle for the daemon.
#[derive(Default)]
pub struct ReadShareController {
    /// The one lock covering toggle + persist (KTD14).
    inner: Mutex<Inner>,
}

impl ReadShareController {
    /// Creates a controller with nothing running.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts the server at daemon boot when `host_share.toml` says it is enabled.
    ///
    /// Never fails the caller: a non-host machine, a disabled share, and a bind failure all
    /// just return (a failure is logged and shown through [`status`](Self::status)).
    ///
    /// # Inputs
    ///
    /// * `ctx` — environment for this call.
    pub fn start_if_enabled(&self, ctx: &ReadShareContext) {
        let mut inner = self.lock();
        let Some(root) = ctx.backup_root.as_deref() else {
            return;
        };
        if inner.serving.is_some() {
            return;
        }
        let settings = load_read_share_settings_from(&ctx.settings_path).settings;
        if !settings.enabled {
            return;
        }
        if let Err(err) = start_locked(&mut inner, ctx, root, &settings) {
            tracing::error!("read share failed to start at boot: {err}");
        }
    }

    /// Switches the share on or off and persists the choice.
    ///
    /// Enabling binds within this call and writes `enabled = true` only after the bind
    /// succeeded; a bind failure is returned as the error and the file is left alone. Enabling
    /// while already serving binds nothing new. Disabling stops the server first, then
    /// persists, so a failed write still leaves the port closed.
    ///
    /// # Inputs
    ///
    /// * `ctx` — environment for this call.
    /// * `enabled` — desired state.
    ///
    /// # Returns
    ///
    /// Fresh status on success; `Err(BackrError::Msg)` on a non-host machine,
    /// `Err(BackrError::Io)` for a bind or settings-write failure.
    pub fn set_enabled(
        &self,
        ctx: &ReadShareContext,
        enabled: bool,
    ) -> Result<ReadShareStatus, BackrError> {
        let mut inner = self.lock();
        let mut settings = load_read_share_settings_from(&ctx.settings_path).settings;

        if !enabled {
            // A share that is already serving must stay stoppable even if the host marker
            // has since vanished or become unreadable; only an idle non-host is refused.
            if inner.serving.is_none() {
                require_host_root(ctx)?;
            }
            // Dropping the handle stops the server and closes the port before we persist.
            inner.serving = None;
            inner.last_error = None;
            settings.enabled = false;
            save_read_share_settings_to(&ctx.settings_path, &settings)?;
            return Ok(build_status(&inner, ctx));
        }

        let root = require_host_root(ctx)?;
        if inner.serving.is_none() {
            // Record the mount state now so a later vanished mount is detectable. A missing
            // root keeps the previous record, since it cannot be probed.
            if root.exists() {
                settings.root_was_mount_point = (ctx.mount_probe)(root);
            }
            start_locked(&mut inner, ctx, root, &settings)?;
        }
        settings.enabled = true;
        // Switching the share on from anywhere retires the one-time dashboard notice.
        settings.notice_dismissed = true;
        if let Err(err) = save_read_share_settings_to(&ctx.settings_path, &settings) {
            // Do not leave a share open that the file does not know about.
            inner.serving = None;
            return Err(err);
        }
        Ok(build_status(&inner, ctx))
    }

    /// Reports what the share is doing right now.
    ///
    /// # Inputs
    ///
    /// * `ctx` — environment for this call.
    ///
    /// # Returns
    ///
    /// The current status; the port is the real bound port while serving, otherwise the
    /// configured one.
    pub fn status(&self, ctx: &ReadShareContext) -> ReadShareStatus {
        let inner = self.lock();
        build_status(&inner, ctx)
    }

    /// Marks the one-time dashboard notice as dismissed.
    ///
    /// # Inputs
    ///
    /// * `ctx` — environment for this call.
    ///
    /// # Returns
    ///
    /// Fresh status; `Err` when the settings file cannot be written.
    pub fn dismiss_notice(&self, ctx: &ReadShareContext) -> Result<ReadShareStatus, BackrError> {
        let inner = self.lock();
        let mut settings = load_read_share_settings_from(&ctx.settings_path).settings;
        settings.notice_dismissed = true;
        save_read_share_settings_to(&ctx.settings_path, &settings)?;
        Ok(build_status(&inner, ctx))
    }

    /// Acquires the controller lock, recovering from poisoning (the guarded data stays
    /// consistent because every mutation is a single assignment).
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Returns the backup root, or the not-a-host error (mapped to `InvalidInput`, KTD16).
///
/// # Inputs
///
/// * `ctx` — environment for this call.
///
/// # Returns
///
/// The root path, or `Err(BackrError::Msg)` when the machine has no host marker.
fn require_host_root(ctx: &ReadShareContext) -> Result<&Path, BackrError> {
    ctx.backup_root.as_deref().ok_or_else(|| {
        BackrError::Msg("this machine is not a backup host, so it cannot share backups".into())
    })
}

/// Binds the server and stores it in `inner`, recording or clearing `last_error`.
///
/// # Inputs
///
/// * `inner` — locked controller state.
/// * `ctx` — environment (server limits, mount probe).
/// * `root` — backup root to serve.
/// * `settings` — settings supplying the port and the recorded mount-point flag.
///
/// # Returns
///
/// `Ok(())` once serving; `Err(BackrError::Io)` when the port cannot be bound.
fn start_locked(
    inner: &mut Inner,
    ctx: &ReadShareContext,
    root: &Path,
    settings: &ReadShareSettings,
) -> Result<(), BackrError> {
    let storage = make_storage_check(
        root.to_path_buf(),
        settings.root_was_mount_point,
        Arc::clone(&ctx.mount_probe),
    );
    // start_read_share_server(root, port, storage_check, config): binds 0.0.0.0:port and
    // spawns the accept thread; bind failure is BackrError::Io and leaves nothing listening.
    match start_read_share_server(
        root,
        settings.port,
        Arc::clone(&storage),
        ctx.server_config.clone(),
    ) {
        Ok(handle) => {
            inner.serving = Some(Serving { handle, storage });
            inner.last_error = None;
            Ok(())
        }
        Err(err) => {
            inner.last_error = Some(err.to_string());
            Err(err)
        }
    }
}

/// Builds the per-request storage check (KTD11).
///
/// # Inputs
///
/// * `root` — backup root.
/// * `was_mount_point` — whether the root was a mount point when the share was enabled.
/// * `probe` — mount-point check.
///
/// # Returns
///
/// A closure that is true when the root is an openable directory and, if it used to be a
/// mount point, still is one.
fn make_storage_check(root: PathBuf, was_mount_point: bool, probe: MountProbe) -> StorageCheck {
    Arc::new(move || root.is_dir() && (!was_mount_point || probe(&root)))
}

/// Assembles the status value from controller state and the settings file.
///
/// # Inputs
///
/// * `inner` — locked controller state.
/// * `ctx` — environment for this call.
///
/// # Returns
///
/// The status; `last_error` is only reported in the `FailedToStart` state.
fn build_status(inner: &Inner, ctx: &ReadShareContext) -> ReadShareStatus {
    let loaded = load_read_share_settings_from(&ctx.settings_path);
    let settings = loaded.settings;
    let is_host = ctx.backup_root.is_some();

    let (state, port) = match &inner.serving {
        Some(serving) => {
            let state = if (serving.storage)() {
                ReadShareState::Serving
            } else {
                ReadShareState::StorageNotAvailable
            };
            (state, serving.handle.port())
        }
        None if settings.enabled && is_host => (ReadShareState::FailedToStart, settings.port),
        None => (ReadShareState::Off, settings.port),
    };
    let last_error = match state {
        ReadShareState::FailedToStart => inner.last_error.clone(),
        _ => None,
    };
    ReadShareStatus {
        state,
        port,
        addresses: lan_addresses(),
        last_error,
        settings_unreadable: loaded.unreadable,
        notice_dismissed: settings.notice_dismissed,
    }
}

/// Reports whether `path` is the root of a mounted filesystem (device differs from parent's).
///
/// # Inputs
///
/// * `path` — directory to check.
///
/// # Returns
///
/// `true` when `st_dev` of `path` differs from its parent's, or when it has no parent
/// (`/`); `false` when equal or when either side cannot be stat'ed.
pub fn is_mount_point(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return true;
    };
    // Parent of a bare relative name is "", which stats as the current directory.
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    // std::fs::metadata(p): follows symlinks and returns the stat result; `.dev()` is st_dev.
    match (std::fs::metadata(path), std::fs::metadata(parent)) {
        (Ok(child), Ok(parent)) => child.dev() != parent.dev(),
        _ => false,
    }
}

/// Keeps only the private and link-local IPv4 addresses, as plain strings.
///
/// # Inputs
///
/// * `ips` — candidate interface addresses.
///
/// # Returns
///
/// The kept addresses (the same set `is_peer_allowed` serves), loopback excluded.
fn filter_lan_addresses(ips: impl IntoIterator<Item = IpAddr>) -> Vec<String> {
    ips.into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) if is_lan_ipv4(v4) => Some(v4.to_string()),
            _ => None,
        })
        .collect()
}

/// True for RFC 1918 private and 169.254/16 link-local addresses.
///
/// # Inputs
///
/// * `ip` — address to classify.
fn is_lan_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// Lists this machine's LAN IPv4 addresses.
///
/// # Returns
///
/// Addresses from every interface; empty (with a warning logged) when enumeration fails.
fn lan_addresses() -> Vec<String> {
    // if_addrs::get_if_addrs(): all network interfaces; `Interface::ip()` is each address.
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => filter_lan_addresses(interfaces.iter().map(|i| i.ip())),
        Err(err) => {
            tracing::warn!("could not list network interfaces: {err}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;

    /// Unique temp directory per test, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        /// Creates a fresh empty directory under the system temp dir.
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "backrd-read-share-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        /// Removes the directory tree.
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A temp environment: settings file path, existing root, and a context over them.
    struct Env {
        dir: TempDir,
        ctx: ReadShareContext,
    }

    /// Builds an environment whose settings use port 0 (ephemeral) and a fake mount probe
    /// that always answers `false`.
    fn env() -> Env {
        let dir = TempDir::new();
        let root = dir.0.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut ctx = ReadShareContext::new(dir.0.join("host_share.toml"), Some(root));
        ctx.mount_probe = Arc::new(|_| false);
        write_settings(&ctx, |s| s.port = 0);
        Env { dir, ctx }
    }

    /// Rewrites the settings file after applying `edit` to the current contents.
    fn write_settings(ctx: &ReadShareContext, edit: impl FnOnce(&mut ReadShareSettings)) {
        let mut settings = load_read_share_settings_from(&ctx.settings_path).settings;
        edit(&mut settings);
        save_read_share_settings_to(&ctx.settings_path, &settings).unwrap();
    }

    /// Reads the persisted `enabled` flag.
    fn enabled_on_disk(ctx: &ReadShareContext) -> bool {
        load_read_share_settings_from(&ctx.settings_path)
            .settings
            .enabled
    }

    /// True when something accepts TCP connections on loopback `port`.
    fn port_open(port: u16) -> bool {
        std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
    }

    /// Enabling on a free port serves and persists `enabled = true`.
    #[test]
    fn enable_serves_and_persists() {
        let env = env();
        let controller = ReadShareController::new();
        let status = controller.set_enabled(&env.ctx, true).unwrap();
        assert_eq!(status.state, ReadShareState::Serving);
        assert!(port_open(status.port));
        assert!(enabled_on_disk(&env.ctx));
    }

    /// A taken port makes enable fail, leaves the share off, and leaves the file at false.
    #[test]
    fn enable_with_taken_port_errors_and_stays_off() {
        let env = env();
        let blocker = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let taken = blocker.local_addr().unwrap().port();
        write_settings(&env.ctx, |s| s.port = taken);
        let controller = ReadShareController::new();
        let err = controller.set_enabled(&env.ctx, true).unwrap_err();
        assert!(matches!(err, BackrError::Io(_)), "got {err:?}");
        let status = controller.status(&env.ctx);
        assert_eq!(status.state, ReadShareState::Off);
        assert_eq!(status.last_error, None);
        assert!(!enabled_on_disk(&env.ctx));
    }

    /// Disabling closes the port and persists `enabled = false`.
    #[test]
    fn disable_closes_port_and_persists() {
        let env = env();
        let controller = ReadShareController::new();
        let port = controller.set_enabled(&env.ctx, true).unwrap().port;
        let status = controller.set_enabled(&env.ctx, false).unwrap();
        assert_eq!(status.state, ReadShareState::Off);
        assert!(!port_open(port));
        assert!(!enabled_on_disk(&env.ctx));
    }

    /// A second enable succeeds without rebinding (same port).
    #[test]
    fn enable_twice_does_not_rebind() {
        let env = env();
        let controller = ReadShareController::new();
        let first = controller.set_enabled(&env.ctx, true).unwrap();
        let second = controller.set_enabled(&env.ctx, true).unwrap();
        assert_eq!(second.state, ReadShareState::Serving);
        assert_eq!(first.port, second.port);
    }

    /// Ten concurrent mixed toggles leave the file and the port in agreement.
    #[test]
    fn concurrent_toggles_leave_file_and_port_consistent() {
        let env = env();
        let controller = Arc::new(ReadShareController::new());
        let ctx = Arc::new(env.ctx);
        let threads: Vec<_> = (0..10)
            .map(|i| {
                let (controller, ctx) = (Arc::clone(&controller), Arc::clone(&ctx));
                thread::spawn(move || {
                    controller.set_enabled(&ctx, i % 2 == 0).unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let status = controller.status(&ctx);
        let serving = status.state == ReadShareState::Serving;
        assert_eq!(serving, enabled_on_disk(&ctx));
        assert_eq!(serving, port_open(status.port));
        drop(env.dir);
    }

    /// Boot start brings the server up only when the file says enabled.
    #[test]
    fn start_if_enabled_respects_the_file() {
        let env = env();
        let off = ReadShareController::new();
        off.start_if_enabled(&env.ctx);
        assert_eq!(off.status(&env.ctx).state, ReadShareState::Off);

        write_settings(&env.ctx, |s| s.enabled = true);
        let on = ReadShareController::new();
        on.start_if_enabled(&env.ctx);
        let status = on.status(&env.ctx);
        assert_eq!(status.state, ReadShareState::Serving);
        assert!(port_open(status.port));
    }

    /// Boot start with the port taken returns normally and reports "failed to start".
    #[test]
    fn start_if_enabled_with_taken_port_reports_failure() {
        let env = env();
        let blocker = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let taken = blocker.local_addr().unwrap().port();
        write_settings(&env.ctx, |s| {
            s.enabled = true;
            s.port = taken;
        });
        let controller = ReadShareController::new();
        controller.start_if_enabled(&env.ctx);
        let status = controller.status(&env.ctx);
        assert_eq!(status.state, ReadShareState::FailedToStart);
        assert!(status.last_error.is_some());
    }

    /// A missing root still binds; status says storage is not available.
    #[test]
    fn missing_root_binds_and_reports_storage_not_available() {
        let mut env = env();
        env.ctx.backup_root = Some(env.dir.0.join("does-not-exist"));
        let controller = ReadShareController::new();
        let status = controller.set_enabled(&env.ctx, true).unwrap();
        assert_eq!(status.state, ReadShareState::StorageNotAvailable);
        assert!(port_open(status.port));
    }

    /// A root recorded as a mount point whose mount then vanishes reports storage not available.
    #[test]
    fn vanished_mount_reports_storage_not_available() {
        let mut env = env();
        let mounted = Arc::new(AtomicBool::new(true));
        let probe_flag = Arc::clone(&mounted);
        env.ctx.mount_probe = Arc::new(move |_| probe_flag.load(Ordering::SeqCst));
        let controller = ReadShareController::new();
        let status = controller.set_enabled(&env.ctx, true).unwrap();
        assert_eq!(status.state, ReadShareState::Serving);
        assert!(
            load_read_share_settings_from(&env.ctx.settings_path)
                .settings
                .root_was_mount_point
        );
        mounted.store(false, Ordering::SeqCst);
        assert_eq!(
            controller.status(&env.ctx).state,
            ReadShareState::StorageNotAvailable
        );
    }

    /// A failing settings write on disable returns an error, but the port is closed and status is off.
    #[test]
    fn disable_with_unwritable_settings_errors_but_closes_port() {
        let env = env();
        let controller = ReadShareController::new();
        let port = controller.set_enabled(&env.ctx, true).unwrap().port;
        // A directory squatting on the temp-file name makes the atomic write fail everywhere,
        // including when the tests run as root.
        std::fs::create_dir(env.ctx.settings_path.with_extension("toml.tmp")).unwrap();
        assert!(controller.set_enabled(&env.ctx, false).is_err());
        assert!(!port_open(port));
        // The file still says enabled, but nothing serves it, so the controller must not claim "serving".
        assert_ne!(controller.status(&env.ctx).state, ReadShareState::Serving);
    }

    /// Disable followed immediately by enable on the same fixed port succeeds.
    #[test]
    fn disable_then_enable_reuses_the_same_port() {
        let env = env();
        let controller = ReadShareController::new();
        // Let the share pick a free port itself, then pin that port in the settings. Probing
        // for one with a throwaway listener is racy: a process forked by a parallel test can
        // briefly hold a copy of that listener and keep the port busy.
        let port = controller.set_enabled(&env.ctx, true).unwrap().port;
        controller.set_enabled(&env.ctx, false).unwrap();
        write_settings(&env.ctx, |s| s.port = port);
        controller.set_enabled(&env.ctx, true).unwrap();
        controller.set_enabled(&env.ctx, false).unwrap();
        let status = controller.set_enabled(&env.ctx, true).unwrap();
        assert_eq!(status.state, ReadShareState::Serving);
        assert_eq!(status.port, port);
    }

    /// Without a backup root both toggles return the not-a-host error and bind nothing.
    #[test]
    fn non_host_rejects_both_operations() {
        let mut env = env();
        env.ctx.backup_root = None;
        let controller = ReadShareController::new();
        for enabled in [true, false] {
            let err = controller.set_enabled(&env.ctx, enabled).unwrap_err();
            assert!(matches!(err, BackrError::Msg(_)), "got {err:?}");
        }
        assert_eq!(controller.status(&env.ctx).state, ReadShareState::Off);
        assert!(!enabled_on_disk(&env.ctx));
    }

    /// A serving share can still be switched off after the host marker disappears.
    #[test]
    fn disable_works_after_the_host_marker_vanishes() {
        let mut env = env();
        let controller = ReadShareController::new();
        let status = controller.set_enabled(&env.ctx, true).unwrap();
        assert_eq!(status.state, ReadShareState::Serving);

        env.ctx.backup_root = None;
        let status = controller.set_enabled(&env.ctx, false).unwrap();
        assert_eq!(status.state, ReadShareState::Off);
        assert!(!enabled_on_disk(&env.ctx));
    }

    /// Enabling retires the dashboard notice; dismissing sets the flag without enabling.
    #[test]
    fn notice_flag_is_set_by_dismiss_and_by_enable() {
        let env = env();
        let controller = ReadShareController::new();
        assert!(!controller.status(&env.ctx).notice_dismissed);
        let status = controller.dismiss_notice(&env.ctx).unwrap();
        assert!(status.notice_dismissed);
        assert_eq!(status.state, ReadShareState::Off);
    }

    /// Switching the share on sets the notice flag even without an explicit dismissal.
    #[test]
    fn enabling_sets_the_notice_flag() {
        let env = env();
        let controller = ReadShareController::new();
        assert!(
            controller
                .set_enabled(&env.ctx, true)
                .unwrap()
                .notice_dismissed
        );
    }

    /// Only private and link-local IPv4 addresses are listed; loopback, public, and IPv6 are not.
    #[test]
    fn address_filter_keeps_only_lan_ipv4() {
        let ips = [
            "192.168.1.42",
            "10.0.0.5",
            "169.254.3.4",
            "127.0.0.1",
            "8.8.8.8",
            "fe80::1",
        ]
        .iter()
        .map(|s| s.parse::<IpAddr>().unwrap());
        assert_eq!(
            filter_lan_addresses(ips),
            vec!["192.168.1.42", "10.0.0.5", "169.254.3.4"]
        );
    }

    /// The real probe: a plain subdirectory is not a mount point, `/` is.
    #[test]
    fn is_mount_point_distinguishes_subdirectory_from_root() {
        let dir = TempDir::new();
        assert!(!is_mount_point(&dir.0));
        assert!(is_mount_point(Path::new("/")));
    }
}
