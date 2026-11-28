/*
 * Purpose: Opt-in, read-only network share of the backup host's snapshot tree.
 * Role: Groups the pieces every runtime shares for that feature and re-exports their public API:
 *
 *  settings   — `host_share.toml` (enabled flag, port, mount-point record, notice flag): load/save.
 *  types      — IPC request/response structs deserialized identically by the daemon handlers,
 *               the Tauri proxy commands, and the CLI (one definition, no contract drift).
 *  safe_open  — the descriptor walk that maps a raw request path onto a file below `backup_root`
 *               without ever following a symlink (Unix only).
 *  http       — request-head parsing, the `Host` allow-list, and response-head writing (Unix only).
 *  listing    — one-level directory listings rendered as JSON or HTML (Unix only).
 *  server     — the read-only HTTP server with its start/stop handle (Unix only).
 *  client     — the `ureq` HTTP read client: list, download, and probe (Unix only).
 *
 * Nothing here except `settings` writes to the filesystem. The daemon controller that starts
 * and stops the server lives in `backrd`.
 */

#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod http;
#[cfg(unix)]
pub mod listing;
#[cfg(unix)]
pub mod safe_open;
#[cfg(unix)]
pub mod server;
pub mod settings;
pub mod types;

#[cfg(unix)]
pub use client::{
    default_local_name, download_file, encode_remote_path, list_directory, probe_read_share,
    stream_file, DirectoryListing, ShareClientError, ShareEndpoint, DEFAULT_IDLE_TIMEOUT,
};
#[cfg(unix)]
pub use http::{server_header_value, SERVER_PRODUCT};
#[cfg(unix)]
pub use listing::{ListingEntry, ListingKind};
#[cfg(unix)]
pub use safe_open::{open_beneath, open_root, EntryKind, OpenRejection, OpenedEntry};
#[cfg(unix)]
pub use server::{
    is_peer_allowed, start_read_share_server, ReadShareServerConfig, ReadShareServerHandle,
    StorageCheck,
};
pub use settings::{
    load_read_share_settings, load_read_share_settings_from, read_share_settings_path,
    save_read_share_settings, save_read_share_settings_to, LoadedReadShareSettings,
    ReadShareSettings, DEFAULT_READ_SHARE_PORT,
};
pub use types::{
    ReadShareProbeResult, ReadShareProbeState, ReadShareState, ReadShareStatus,
    SetReadShareEnabledRequest,
};
