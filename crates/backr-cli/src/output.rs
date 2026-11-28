/*
 * output.rs — Human-readable formatters for backrd IPC responses.
 *
 * Each public function receives a `&serde_json::Value` result payload (the `result`
 * field of a successful `IpcResponse`) and a `json` flag.  When `json` is `true`
 * the raw JSON is printed instead of the formatted table, which is useful for
 * scripting.
 *
 * All formatters degrade gracefully when expected fields are absent — they print
 * whatever is available rather than panicking.
 */

use backr_core::read_share::{DirectoryListing, ListingEntry, ListingKind, ReadShareState, ReadShareStatus};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Prints `value` as pretty-printed JSON to stdout.
///
/// # Parameters
///
/// - `value` — Any JSON value to print.
fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}

/// Returns a string from a JSON value's field, or a default if absent/not a string.
///
/// # Parameters
///
/// - `obj`     — JSON object to look up.
/// - `key`     — Field name.
/// - `default` — Fallback value.
///
/// # Returns
///
/// The string value or `default`.
fn str_field<'a>(obj: &'a Value, key: &str, default: &'a str) -> &'a str {
    obj.get(key).and_then(|v| v.as_str()).unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Formatters
// ---------------------------------------------------------------------------

/// Prints the backup status summary returned by `get_backup_status`.
///
/// Expected fields in `result`:
///   - `in_progress`   — bool
///   - `last_backup_at`  — RFC-3339 string or null
///   - `next_backup_at`  — RFC-3339 string or null
///   - `active_project`  — string or null
///
/// # Parameters
///
/// - `result` — `result` payload from the daemon response.
/// - `json`   — When true, print raw JSON instead of formatted text.
pub fn print_status(result: &Value, json: bool) {
    if json {
        print_json(result);
        return;
    }
    let in_progress = result
        .get("in_progress")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let last = str_field(result, "last_backup_at", "never");
    let next = str_field(result, "next_backup_at", "unknown");
    let active = result
        .get("active_project")
        .and_then(|v| v.as_str())
        .map(|s| format!(" (backing up: {s})"))
        .unwrap_or_default();

    println!("Backup status");
    println!("  Running:        {}{}", in_progress, active);
    println!("  Last backup:    {last}");
    println!("  Next scheduled: {next}");
}

/// Prints the list of projects returned by `list_projects`.
///
/// Each entry is expected to have:
///   - `name`           — string
///   - `last_backup_at` — RFC-3339 string or null
///   - `snapshot_count` — integer
///
/// # Parameters
///
/// - `result` — `result` payload (a JSON array).
/// - `json`   — When true, print raw JSON instead of formatted text.
pub fn print_projects(result: &Value, json: bool) {
    if json {
        print_json(result);
        return;
    }
    let projects = match result.as_array() {
        Some(arr) => arr,
        None => {
            eprintln!("Unexpected response format (expected an array).");
            return;
        }
    };
    if projects.is_empty() {
        println!("No projects found.");
        return;
    }
    println!("{:<30} {:>10}  Last backup", "Project", "Snapshots");
    println!("{}", "-".repeat(60));
    for p in projects {
        let name = str_field(p, "name", "<unknown>");
        let count = p
            .get("snapshot_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let last = str_field(p, "last_backup_at", "never");
        println!("{:<30} {:>10}  {}", name, count, last);
    }
}

/// Prints the snapshot list returned by `list_snapshots`.
///
/// Each entry is expected to have:
///   - `name` — a timestamp-encoded snapshot directory name (e.g. `2024-01-15_12-30-00`)
///
/// # Parameters
///
/// - `result` — `result` payload (a JSON array).
/// - `json`   — When true, print raw JSON instead of formatted text.
pub fn print_snapshots(result: &Value, json: bool) {
    if json {
        print_json(result);
        return;
    }
    let snapshots = match result.as_array() {
        Some(arr) => arr,
        None => {
            eprintln!("Unexpected response format (expected an array).");
            return;
        }
    };
    if snapshots.is_empty() {
        println!("No snapshots found.");
        return;
    }
    println!("Snapshots ({} total):", snapshots.len());
    for (i, s) in snapshots.iter().enumerate() {
        let name = str_field(s, "name", "<unknown>");
        // Pretty-print: replace underscores with spaces for readability.
        let display = name.replace('_', " ").replacen('-', "/", 2).replacen('-', "/", 1);
        println!("  {:3}. {}  ({})", i + 1, display, name);
    }
}

/// Prints the authorized-key list returned by `host_list_authorized_pubkeys`.
///
/// Each entry shape depends on `host_trust::host_list_authorized_pubkeys_impl`; at minimum
/// the raw `raw_line` field is expected.
///
/// # Parameters
///
/// - `result` — `result` payload (a JSON array).
/// - `json`   — When true, print raw JSON instead of formatted text.
pub fn print_trust_list(result: &Value, json: bool) {
    if json {
        print_json(result);
        return;
    }
    let entries = match result.as_array() {
        Some(arr) => arr,
        None => {
            eprintln!("Unexpected response format (expected an array).");
            return;
        }
    };
    if entries.is_empty() {
        println!("No trusted keys.");
        return;
    }
    println!("Trusted keys ({} total):", entries.len());
    for (i, e) in entries.iter().enumerate() {
        // The entry may carry `key_type`, `fingerprint`, `comment`, or just `raw_line`.
        let key_type = str_field(e, "key_type", "");
        let comment = str_field(e, "comment", "");
        let fp = str_field(e, "fingerprint", "");
        let raw = str_field(e, "raw_line", "");

        if !fp.is_empty() {
            println!("  {:3}. [{}] {} ({})", i + 1, key_type, comment, fp);
        } else if !raw.is_empty() {
            // Truncate very long raw lines for readability.
            let truncated = if raw.len() > 80 {
                format!("{}…", &raw[..77])
            } else {
                raw.to_string()
            };
            println!("  {:3}. {}", i + 1, truncated);
        } else {
            println!(
                "  {:3}. {}",
                i + 1,
                serde_json::to_string(e).unwrap_or_default()
            );
        }
    }
}

/// Prints `value` as pretty-printed JSON to stdout (public re-export for callers that
/// hold a raw value they want formatted as JSON unconditionally).
///
/// # Parameters
///
/// - `value` — Any JSON value to pretty-print.
pub fn print_json_value(value: &Value) {
    print_json(value);
}

/// Prints a generic result value when no specialised formatter exists.
///
/// Prints `null` results as "Done." and all other values as pretty JSON.
///
/// # Parameters
///
/// - `result` — `result` payload from the daemon response.
/// - `json`   — Ignored (always prints pretty JSON or "Done.").
pub fn print_generic(result: &Value, _json: bool) {
    match result {
        Value::Null => println!("Done."),
        other => print_json(other),
    }
}

// ---------------------------------------------------------------------------
// Read-only share
// ---------------------------------------------------------------------------

/// Replaces control characters in `text` with visible escapes so a file name cannot drive the
/// terminal (cursor moves, title changes, and the like).
///
/// # Parameters
///
/// - `text` — a name from a share listing.
///
/// # Returns
///
/// `text` with every control character written as `\xNN` (or `\u{NNNN}` above 0xFF).
pub fn escape_control_chars(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if !c.is_control() {
            escaped.push(c);
            continue;
        }
        let code = c as u32;
        if code <= 0xFF {
            escaped.push_str(&format!("\\x{code:02x}"));
        } else {
            escaped.push_str(&format!("\\u{{{code:x}}}"));
        }
    }
    escaped
}

/// Formats one listing entry as `<kind> <size> <modified> <name>`.
///
/// # Parameters
///
/// - `entry`           — the listing entry.
/// - `escape_controls` — escape control characters in the name (set when stdout is a terminal).
///
/// # Returns
///
/// The line without a trailing newline; directories get a `/` suffix and a `-` size.
pub fn format_listing_line(entry: &ListingEntry, escape_controls: bool) -> String {
    let kind = match entry.kind {
        ListingKind::Dir => "dir",
        ListingKind::File => "file",
        ListingKind::Symlink => "symlink",
        ListingKind::Other => "other",
    };
    let size = match entry.kind {
        ListingKind::File => entry.size.to_string(),
        _ => "-".to_string(),
    };
    let modified = chrono::DateTime::from_timestamp(entry.modified, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string());
    let name = if escape_controls {
        escape_control_chars(&entry.name)
    } else {
        entry.name.clone()
    };
    let suffix = if entry.kind == ListingKind::Dir { "/" } else { "" };
    format!("{kind:<7} {size:>12} {modified}  {name}{suffix}")
}

/// Returns a copy of a listing with control characters escaped in its path and entry names.
///
/// # Parameters
///
/// - `listing` — the fetched directory.
///
/// # Returns
///
/// The same listing, safe to print to a terminal.
fn escape_listing_names(listing: &DirectoryListing) -> DirectoryListing {
    let mut escaped = listing.clone();
    escaped.path = escape_control_chars(&escaped.path);
    for entry in &mut escaped.entries {
        entry.name = escape_control_chars(&entry.name);
    }
    escaped
}

/// Prints a directory listing, one entry per line, or as JSON.
///
/// # Parameters
///
/// - `listing`         — the fetched directory.
/// - `json`            — print the listing as JSON.
/// - `escape_controls` — escape control characters in names (set when stdout is a terminal).
pub fn print_share_listing(listing: &DirectoryListing, json: bool, escape_controls: bool) {
    if json {
        // JSON escaping leaves DEL and C1 controls raw, so on a terminal the names are
        // escaped first; piped output keeps the exact names.
        let escaped;
        let listing = if escape_controls {
            escaped = escape_listing_names(listing);
            &escaped
        } else {
            listing
        };
        match serde_json::to_value(listing) {
            Ok(value) => print_json(&value),
            Err(e) => eprintln!("could not render listing: {e}"),
        }
        return;
    }
    for entry in &listing.entries {
        println!("{}", format_listing_line(entry, escape_controls));
    }
}

/// Prints the read-share status returned by the share IPC methods.
///
/// # Parameters
///
/// - `status` — the daemon's `ReadShareStatus`.
/// - `raw`    — the same payload as received, printed when `json` is set.
/// - `json`   — print raw JSON instead of formatted text.
pub fn print_share_status(status: &ReadShareStatus, raw: &Value, json: bool) {
    if json {
        print_json(raw);
        return;
    }
    let state = match status.state {
        ReadShareState::Off => "off",
        ReadShareState::Serving => "on (serving)",
        ReadShareState::StorageNotAvailable => "on, but the backup storage is not available",
        ReadShareState::FailedToStart => "on, but it failed to start",
    };
    println!("Read-only share: {state}");
    println!("  Port: {}", status.port);
    if status.state != ReadShareState::Off {
        for address in &status.addresses {
            println!("  Address: http://{address}:{}/", status.port);
        }
    }
    if let Some(error) = &status.last_error {
        println!("  Last error: {error}");
    }
    if status.settings_unreadable {
        println!("  Warning: host_share.toml could not be read; defaults are in use.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a file entry with the given name.
    fn entry(name: &str, kind: ListingKind) -> ListingEntry {
        ListingEntry {
            name: name.to_string(),
            href: format!("/{name}"),
            kind,
            size: 42,
            modified: 0,
        }
    }

    /// An ESC byte in a name is escaped for the terminal and intact in JSON.
    #[test]
    fn escapes_esc_for_terminal_but_not_json() {
        let hostile = entry("a\x1b[2Jb", ListingKind::File);
        let line = format_listing_line(&hostile, true);
        assert!(line.contains("a\\x1b[2Jb"));
        assert!(!line.contains('\x1b'));
        assert!(format_listing_line(&hostile, false).contains('\x1b'));

        let listing = DirectoryListing {
            path: "/".into(),
            entries: vec![hostile],
        };
        let json = serde_json::to_string(&listing).unwrap();
        let back: DirectoryListing = serde_json::from_str(&json).unwrap();
        assert_eq!(back.entries[0].name, "a\x1b[2Jb");
    }

    /// Directories show a slash and no size.
    #[test]
    fn directory_line_has_slash_and_dash() {
        let line = format_listing_line(&entry("proj", ListingKind::Dir), false);
        assert!(line.starts_with("dir"));
        assert!(line.ends_with("proj/"));
        assert!(line.contains(" -"));
    }
}
