/*
 * Purpose: Opt-in, read-only network share of the backup host's snapshot tree.
 * Role: Groups the pieces every runtime shares for that feature and re-exports their public API:
 *
 *  settings   — `host_share.toml` (enabled flag, port, mount-point record, notice flag): load/save.
 *  types      — IPC request/response structs deserialized identically by the daemon handlers,
 *               the Tauri proxy commands, and the CLI (one definition, no contract drift).
 *  safe_open  — the descriptor walk that maps a raw request path onto a file below `backup_root`
 *               without ever following a symlink (Unix only).
 *
 * This module holds only the pure logic. The HTTP server that uses it, and the daemon controller
 * that starts and stops that server, live elsewhere.
 */

#[cfg(unix)]
pub mod safe_open;
pub mod settings;
pub mod types;

#[cfg(unix)]
pub use safe_open::{open_beneath, open_root, EntryKind, OpenRejection, OpenedEntry};
pub use settings::{
    load_read_share_settings, load_read_share_settings_from, read_share_settings_path,
    save_read_share_settings, save_read_share_settings_to, LoadedReadShareSettings,
    ReadShareSettings, DEFAULT_READ_SHARE_PORT,
};
pub use types::{
    ReadShareProbeResult, ReadShareProbeState, ReadShareState, ReadShareStatus,
    SetReadShareEnabledRequest,
};
