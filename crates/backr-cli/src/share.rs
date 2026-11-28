/*
 * share.rs — The `backr share` subcommand group.
 *
 * Role: controls the host's opt-in read-only share and reads from one.
 *
 *   share on | off | status   → daemon IPC (`set_read_share_enabled`, `get_read_share_status`);
 *                               host machines only.
 *   share ls [PATH]           → HTTP straight to the host's share (listing as JSON).
 *   share get REMOTE [LOCAL]  → HTTP straight to the host's share (file download).
 *
 * `ls` and `get` never touch the daemon (KTD8): they resolve the host from `--host`, else
 * `remote.host` in the client config, and the port from `--port`, else 22257. The blocking
 * HTTP client from `backr_core::read_share` runs inside `spawn_blocking`.
 */

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use backr_core::read_share::{
    default_local_name, download_file, encode_remote_path, list_directory, stream_file,
    ReadShareStatus, SetReadShareEnabledRequest, ShareEndpoint, DEFAULT_IDLE_TIMEOUT,
    DEFAULT_READ_SHARE_PORT,
};
use clap::{Args, Subcommand};

use crate::{client, output};

/// How long `ls` waits for the share to start answering.
const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// Arguments for the `share` subcommand group.
#[derive(Args, Debug)]
pub struct ShareArgs {
    #[command(subcommand)]
    pub action: ShareAction,
}

/// Sub-actions under `share`.
#[derive(Subcommand, Debug)]
pub enum ShareAction {
    /// Switch the read-only share on (backup hosts only).
    On,
    /// Switch the read-only share off (backup hosts only).
    Off,
    /// Show whether the share is on, its port, and its addresses (backup hosts only).
    Status,
    /// List a directory of a host's share (default: the root).
    Ls {
        /// Path below the share root, e.g. `myproject/2026-01-01T00-00-00Z`.
        path: Option<String>,
        #[command(flatten)]
        target: ShareTarget,
    },
    /// Download one file from a host's share into the current directory.
    Get {
        /// Path of the file below the share root.
        remote: String,
        /// Local destination: a file name, an existing directory, or `-` for stdout.
        local: Option<String>,
        /// Same as LOCAL (`-o -` writes to stdout).
        #[arg(short = 'o', long = "output", conflicts_with = "local")]
        output: Option<String>,
        /// Overwrite the destination if it exists.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        target: ShareTarget,
    },
}

/// Which share the read commands talk to.
#[derive(Args, Debug)]
pub struct ShareTarget {
    /// Host address of the share (default: `remote.host` from the client config).
    #[arg(long)]
    pub host: Option<String>,
    /// Port of the share.
    #[arg(long, default_value_t = DEFAULT_READ_SHARE_PORT)]
    pub port: u16,
}

/// Reports whether an action reads over HTTP only and so must not poke the daemon.
///
/// # Parameters
///
/// - `args` — the parsed `share` arguments.
///
/// # Returns
///
/// `true` for `ls` and `get`.
pub fn is_direct_read(args: &ShareArgs) -> bool {
    matches!(args.action, ShareAction::Ls { .. } | ShareAction::Get { .. })
}

/// Runs a `share` action.
///
/// # Parameters
///
/// - `args` — parsed `share` arguments.
/// - `json` — the global `--json` flag.
///
/// # Returns
///
/// `Ok(())` on success; `Err` with a user-facing message otherwise.
pub async fn run(args: ShareArgs, json: bool) -> Result<()> {
    match args.action {
        ShareAction::On => set_enabled(true, json).await,
        ShareAction::Off => set_enabled(false, json).await,
        ShareAction::Status => {
            let raw = client::send_command("get_read_share_status", serde_json::json!({})).await?;
            print_status(raw, json)
        }
        ShareAction::Ls { path, target } => {
            let endpoint = resolve_endpoint(target)?;
            tokio::task::spawn_blocking(move || run_ls(&endpoint, path.as_deref(), json))
                .await
                .context("listing task failed")?
        }
        ShareAction::Get {
            remote,
            local,
            output,
            force,
            target,
        } => {
            let endpoint = resolve_endpoint(target)?;
            let destination = local.or(output);
            tokio::task::spawn_blocking(move || {
                run_get(&endpoint, &remote, destination.as_deref(), force, json)
            })
            .await
            .context("download task failed")?
        }
    }
}

/// Switches the share on or off through the daemon and prints the resulting status.
async fn set_enabled(enabled: bool, json: bool) -> Result<()> {
    let params = serde_json::to_value(SetReadShareEnabledRequest { enabled })?;
    let raw = client::send_command("set_read_share_enabled", params).await?;
    print_status(raw, json)
}

/// Decodes a `ReadShareStatus` payload and prints it.
fn print_status(raw: serde_json::Value, json: bool) -> Result<()> {
    let status: ReadShareStatus =
        serde_json::from_value(raw.clone()).context("unexpected share status from the daemon")?;
    output::print_share_status(&status, &raw, json);
    Ok(())
}

/// Chooses the host to read from.
///
/// # Parameters
///
/// - `flag`        — the `--host` value.
/// - `config_host` — `remote.host` from the client config, when one exists.
///
/// # Returns
///
/// The flag when given, else the config host; an error naming `--host` when neither exists.
fn pick_host(flag: Option<String>, config_host: Option<String>) -> Result<String> {
    if let Some(host) = flag.filter(|h| !h.is_empty()) {
        return Ok(host);
    }
    match config_host.filter(|h| !h.is_empty()) {
        Some(host) => Ok(host),
        None => bail!("no host known: pass --host <address> (this machine has no paired host)"),
    }
}

/// Resolves the endpoint of the share from the flags and, failing that, the client config.
fn resolve_endpoint(target: ShareTarget) -> Result<ShareEndpoint> {
    let host = match target.host {
        Some(host) => pick_host(Some(host), None)?,
        None => {
            // load_config(): reads ~/.config/backr/config.toml; Ok(None) when unpaired.
            let config = backr_core::config::load_config().context("could not read the config")?;
            pick_host(None, config.map(|c| c.remote.host))?
        }
    };
    Ok(ShareEndpoint {
        host,
        port: target.port,
    })
}

/// Lists a directory and prints it.
fn run_ls(endpoint: &ShareEndpoint, path: Option<&str>, json: bool) -> Result<()> {
    let url_path = encode_remote_path(path.unwrap_or("/"), true);
    let listing = list_directory(endpoint, &url_path, LIST_TIMEOUT)?;
    // Escape control characters only when a person is reading the output on a terminal.
    let escape = std::io::stdout().is_terminal();
    output::print_share_listing(&listing, json, escape);
    Ok(())
}

/// Picks the local file path for a download.
///
/// # Parameters
///
/// - `remote`      — remote path as typed.
/// - `destination` — LOCAL / `-o` value, if any.
///
/// # Returns
///
/// The destination path: the final segment of `remote` in the current directory by default,
/// inside `destination` when that is an existing directory, else `destination` itself.
fn local_destination(remote: &str, destination: Option<&str>) -> Result<PathBuf> {
    let name = default_local_name(remote)
        .with_context(|| format!("{remote:?} names a directory, not a file"));
    match destination {
        None => Ok(PathBuf::from(name?)),
        Some(dest) if Path::new(dest).is_dir() => Ok(Path::new(dest).join(name?)),
        Some(dest) => Ok(PathBuf::from(dest)),
    }
}

/// Downloads a file to disk or stdout and reports the outcome.
fn run_get(
    endpoint: &ShareEndpoint,
    remote: &str,
    destination: Option<&str>,
    force: bool,
    json: bool,
) -> Result<()> {
    let url_path = encode_remote_path(remote, false);
    if destination == Some("-") {
        return get_to_stdout(endpoint, &url_path);
    }
    let local = local_destination(remote, destination)?;
    let bytes = download_file(endpoint, &url_path, &local, force, DEFAULT_IDLE_TIMEOUT)?;
    if json {
        let report = serde_json::json!({ "path": local, "bytes": bytes });
        output::print_json_value(&report);
    } else {
        println!("saved {} ({bytes} bytes)", local.display());
    }
    Ok(())
}

/// Streams a file to stdout, refusing to dump bytes onto a terminal.
fn get_to_stdout(endpoint: &ShareEndpoint, url_path: &str) -> Result<()> {
    let stdout = std::io::stdout();
    if stdout.is_terminal() {
        bail!("refusing to write file data to a terminal; redirect stdout or use a file name");
    }
    let mut lock = stdout.lock();
    stream_file(endpoint, url_path, DEFAULT_IDLE_TIMEOUT, &mut |bytes| {
        lock.write_all(bytes)
    })?;
    lock.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The flag wins over the config host; the config host is the fallback; neither errors.
    #[test]
    fn host_resolution_order() {
        assert_eq!(pick_host(Some("a".into()), Some("b".into())).unwrap(), "a");
        assert_eq!(pick_host(None, Some("b".into())).unwrap(), "b");
        let err = pick_host(None, None).unwrap_err().to_string();
        assert!(err.contains("--host"));
    }

    /// A remote path writes its final segment into the current directory by default.
    #[test]
    fn destination_defaults_to_final_segment() {
        assert_eq!(
            local_destination("a/b/c.txt", None).unwrap(),
            PathBuf::from("c.txt")
        );
        assert!(local_destination("a/b/", None).is_err());
        assert_eq!(
            local_destination("a/c.txt", Some("out.txt")).unwrap(),
            PathBuf::from("out.txt")
        );
    }
}
