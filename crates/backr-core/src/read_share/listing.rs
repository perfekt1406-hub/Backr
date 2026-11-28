/*
 * Purpose: Directory listings of the read share: reading one directory level and rendering it.
 * Role: Used by `server.rs` once the descriptor walk has produced an open directory. Entries are
 *       read from that descriptor (never by path) and each is described with a no-follow `statat`,
 *       so a symlink is reported as a symlink and never looked through. The same entry list is
 *       rendered as JSON for tools or as a minimal HTML index for browsers. Every `href` is
 *       root-absolute and percent-encoded from the raw name bytes, and every name shown in HTML
 *       is escaped, because the names are written by paired laptops and are not trusted.
 *       Nothing in this file opens anything for writing.
 */

use std::os::fd::BorrowedFd;

use rustix::fs::{AtFlags, Dir, FileType};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::http::percent_encode_path;

/// What a listed entry is, from its own (never followed) `lstat`-style lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListingKind {
    /// A directory; its `href` ends with `/` and can be listed.
    Dir,
    /// A regular file; its `href` can be downloaded.
    File,
    /// A symbolic link; listed, never served.
    Symlink,
    /// Anything else (FIFO, socket, device); listed, never served.
    Other,
}

/// One child of a listed directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListingEntry {
    /// Entry name for display; bytes that are not UTF-8 are replaced, so never build a URL
    /// from it.
    pub name: String,
    /// Root-absolute, percent-encoded URL path of the entry, built from the raw name bytes.
    /// Directories end with `/`.
    pub href: String,
    /// Kind of the entry.
    pub kind: ListingKind,
    /// Size in bytes (meaningful for regular files).
    pub size: u64,
    /// Last modification time, in whole seconds since the Unix epoch.
    pub modified: i64,
}

/// JSON document sent for a directory request.
#[derive(Debug, Serialize)]
struct ListingDocument<'a> {
    /// The listed directory's path for display (lossy UTF-8), starting and ending with `/`.
    path: String,
    /// The directory's children, directories first, then by name.
    entries: &'a [ListingEntry],
}

/// Most entries a single listing may hold; larger directories are refused.
pub const MAX_LISTING_ENTRIES: usize = 100_000;

/// Reads one level of an open directory into sorted listing entries.
///
/// # Inputs
///
/// * `directory` — descriptor of the directory to list, as returned by the descriptor walk.
/// * `decoded_dir_path` — the directory's decoded request path, starting and ending with
///   `/` (just `/` for the root); used as the prefix of every `href`.
///
/// # Returns
///
/// The entries sorted directories first and then by name, without `.` and `..`; an entry
/// that disappears while being read is skipped. `Err` when the directory cannot be read or
/// holds more than [`MAX_LISTING_ENTRIES`] entries.
pub fn read_listing(
    directory: BorrowedFd<'_>,
    decoded_dir_path: &[u8],
) -> std::io::Result<Vec<ListingEntry>> {
    // Dir::read_from(fd): re-opens the directory behind `fd` (openat "." on the descriptor,
    // not a path lookup) and returns an iterator over its entries.
    let reader = Dir::read_from(directory)?;
    let mut entries = Vec::new();
    for item in reader {
        let item = item?;
        let name = item.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        if let Some(entry) = describe_entry(directory, decoded_dir_path, name) {
            // Bound the memory one request can pin; a larger directory is refused outright
            // rather than silently truncated.
            if entries.len() >= MAX_LISTING_ENTRIES {
                return Err(std::io::Error::other("directory has too many entries to list"));
            }
            entries.push(entry);
        }
    }
    sort_entries(&mut entries);
    Ok(entries)
}

/// Builds the listing entry for one directory child.
///
/// # Inputs
///
/// * `directory` — descriptor of the directory holding the entry.
/// * `decoded_dir_path` — decoded request path of that directory (ends with `/`).
/// * `name` — raw entry name bytes.
///
/// # Returns
///
/// The entry, or `None` when it no longer exists (removed between being read and being
/// described). An entry that exists but cannot be described is listed as `other`.
fn describe_entry(
    directory: BorrowedFd<'_>,
    decoded_dir_path: &[u8],
    name: &[u8],
) -> Option<ListingEntry> {
    // rustix::fs::statat(dirfd, name, flags): fstatat(2) relative to `dirfd`. With
    // SYMLINK_NOFOLLOW a symlink is described itself instead of its target.
    let (kind, size, modified) =
        match rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => (
                // FileType::from_raw_mode(mode): extracts the file type bits of `st_mode`.
                kind_of(FileType::from_raw_mode(stat.st_mode)),
                // A negative size cannot occur for a real file; treat it as empty.
                u64::try_from(stat.st_size).unwrap_or(0),
                stat.st_mtime,
            ),
            Err(errno) if errno == Errno::NOENT => return None,
            Err(_) => (ListingKind::Other, 0, 0),
        };
    Some(ListingEntry {
        // from_utf8_lossy: display text; invalid bytes become U+FFFD.
        name: String::from_utf8_lossy(name).into_owned(),
        href: entry_href(decoded_dir_path, name, kind),
        kind,
        size,
        modified,
    })
}

/// Maps a file type onto the kind reported in listings.
///
/// # Inputs
///
/// * `file_type` — the type from the entry's own stat.
///
/// # Returns
///
/// `Dir`, `File`, `Symlink`, or `Other` for everything else.
fn kind_of(file_type: FileType) -> ListingKind {
    match file_type {
        FileType::Directory => ListingKind::Dir,
        FileType::RegularFile => ListingKind::File,
        FileType::Symlink => ListingKind::Symlink,
        _ => ListingKind::Other,
    }
}

/// Builds the URL path of an entry.
///
/// # Inputs
///
/// * `decoded_dir_path` — decoded request path of the containing directory (ends with `/`).
/// * `name` — raw entry name bytes.
/// * `kind` — kind of the entry; directories get a trailing `/`.
///
/// # Returns
///
/// A root-absolute path with every byte outside the URL-safe set percent-encoded, so a
/// name such as `javascript:x` can never be read as a scheme.
fn entry_href(decoded_dir_path: &[u8], name: &[u8], kind: ListingKind) -> String {
    // percent_encode_path(bytes): `%XX`-encodes everything except letters, digits, -._~ and /.
    let mut href = percent_encode_path(decoded_dir_path);
    if !href.starts_with('/') {
        href.insert(0, '/');
    }
    if !href.ends_with('/') {
        href.push('/');
    }
    // The name is encoded on its own so that nothing in it is treated as a separator.
    href.push_str(&percent_encode_path(name).replace('/', "%2F"));
    if kind == ListingKind::Dir {
        href.push('/');
    }
    href
}

/// Sorts entries directories first, then by name.
///
/// # Inputs
///
/// * `entries` — the entries to sort in place.
///
/// # Returns
///
/// Nothing; `entries` is ordered on return. The `href` breaks ties between two names that
/// display identically (distinct non-UTF-8 names), keeping the order deterministic.
fn sort_entries(entries: &mut [ListingEntry]) {
    entries.sort_by(|a, b| {
        let a_key = (a.kind != ListingKind::Dir, &a.name, &a.href);
        let b_key = (b.kind != ListingKind::Dir, &b.name, &b.href);
        a_key.cmp(&b_key)
    });
}

/// Renders a listing as JSON.
///
/// # Inputs
///
/// * `decoded_dir_path` — decoded request path of the listed directory.
/// * `entries` — the directory's entries, already sorted.
///
/// # Returns
///
/// The UTF-8 bytes of `{"path": ..., "entries": [{name, href, kind, size, modified}, ...]}`,
/// or the serializer's error.
pub fn render_json(
    decoded_dir_path: &[u8],
    entries: &[ListingEntry],
) -> Result<Vec<u8>, serde_json::Error> {
    let document = ListingDocument {
        path: String::from_utf8_lossy(decoded_dir_path).into_owned(),
        entries,
    };
    // serde_json::to_vec(value): serializes to compact JSON bytes; control characters in
    // strings are escaped by the serializer.
    serde_json::to_vec(&document)
}

/// Renders a listing as a minimal HTML index page.
///
/// # Inputs
///
/// * `decoded_dir_path` — decoded request path of the listed directory.
/// * `entries` — the directory's entries, already sorted.
///
/// # Returns
///
/// The UTF-8 bytes of a page with the path as heading, a parent link (except at the root),
/// and one table row per entry: name, human-readable size, modification time. Directories
/// and files link to their `href`; symlinks and other entries are plain text.
pub fn render_html(decoded_dir_path: &[u8], entries: &[ListingEntry]) -> Vec<u8> {
    let title = escape_html(&String::from_utf8_lossy(decoded_dir_path));
    let mut page = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>Backr read share: {title}</title>\n</head>\n<body>\n<h1>{title}</h1>\n"
    );
    if let Some(parent) = parent_href(decoded_dir_path) {
        page.push_str(&format!("<p><a href=\"{parent}\">Parent directory</a></p>\n"));
    }
    page.push_str("<table>\n<tr><th>Name</th><th>Size</th><th>Modified</th></tr>\n");
    for entry in entries {
        page.push_str(&render_html_row(entry));
    }
    page.push_str("</table>\n</body>\n</html>\n");
    page.into_bytes()
}

/// Renders one table row of the HTML index.
///
/// # Inputs
///
/// * `entry` — the entry to show.
///
/// # Returns
///
/// A `<tr>` line. The name is HTML-escaped; only `dir` and `file` entries are links.
fn render_html_row(entry: &ListingEntry) -> String {
    let name = escape_html(&entry.name);
    let name_cell = match entry.kind {
        // The href is percent-encoded ASCII, so it needs no further escaping in an attribute.
        ListingKind::Dir => format!("<a href=\"{}\">{name}/</a>", entry.href),
        ListingKind::File => format!("<a href=\"{}\">{name}</a>", entry.href),
        ListingKind::Symlink => format!("{name} (symlink, not served)"),
        ListingKind::Other => format!("{name} (special file, not served)"),
    };
    let size_cell = match entry.kind {
        ListingKind::File => human_size(entry.size),
        _ => "-".to_string(),
    };
    format!(
        "<tr><td>{name_cell}</td><td>{size_cell}</td><td>{}</td></tr>\n",
        format_modified(entry.modified)
    )
}

/// Returns the URL path of a directory's parent.
///
/// # Inputs
///
/// * `decoded_dir_path` — decoded request path of a directory, for example `/a/b/`.
///
/// # Returns
///
/// The percent-encoded parent path ending with `/` (`/a/` for `/a/b/`), or `None` for the
/// root, which has no parent inside the share.
fn parent_href(decoded_dir_path: &[u8]) -> Option<String> {
    let segments: Vec<&[u8]> = decoded_dir_path
        .split(|byte| *byte == b'/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let (_current, ancestors) = segments.split_last()?;
    let mut parent = String::from("/");
    for segment in ancestors {
        parent.push_str(&percent_encode_path(segment));
        parent.push('/');
    }
    Some(parent)
}

/// Escapes text for use in HTML element content or a double-quoted attribute.
///
/// # Inputs
///
/// * `text` — untrusted text (an entry name or a path).
///
/// # Returns
///
/// The text with `&`, `<`, `>`, `"`, and `'` replaced by character references.
pub fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Formats a byte count for people.
///
/// # Inputs
///
/// * `bytes` — size in bytes.
///
/// # Returns
///
/// `"<n> B"` below 1024, otherwise one decimal in the largest binary unit that keeps the
/// number at or above 1 (`KiB`, `MiB`, `GiB`, `TiB`).
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    // Precision loss in the u64 -> f64 conversion is irrelevant at one displayed decimal.
    let mut value = bytes as f64 / 1024.0;
    let mut unit = UNITS[0];
    for next_unit in &UNITS[1..] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next_unit;
    }
    format!("{value:.1} {unit}")
}

/// Formats a modification time for the HTML index.
///
/// # Inputs
///
/// * `unix_seconds` — seconds since the Unix epoch.
///
/// # Returns
///
/// `YYYY-MM-DD HH:MM UTC` (snapshot names and logs are UTC too), or `-` for a timestamp
/// outside the representable range.
fn format_modified(unix_seconds: i64) -> String {
    // chrono::DateTime::from_timestamp(secs, nanos): UTC date-time, or None when out of range.
    match chrono::DateTime::from_timestamp(unix_seconds, 0) {
        Some(moment) => moment.format("%Y-%m-%d %H:%M UTC").to_string(),
        None => "-".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_share::safe_open::open_root;
    use std::ffi::OsStr;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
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
            "backr-share-listing-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Builds an entry without touching the filesystem.
    ///
    /// # Inputs
    ///
    /// * `name` — display name; also used (encoded) as the href under `/d/`.
    /// * `kind` — kind of the entry.
    ///
    /// # Returns
    ///
    /// An entry of 2048 bytes modified at the Unix epoch plus one day.
    fn entry(name: &str, kind: ListingKind) -> ListingEntry {
        ListingEntry {
            name: name.to_string(),
            href: entry_href(b"/d/", name.as_bytes(), kind),
            kind,
            size: 2048,
            modified: 86_400,
        }
    }

    /// One level is read: kinds, sizes, hrefs, order, and no recursion.
    #[test]
    fn reads_one_level_sorted_dirs_first() {
        let root = make_temp_dir("level");
        std::fs::create_dir_all(root.join("zeta").join("nested")).unwrap();
        std::fs::create_dir(root.join("alpha dir")).unwrap();
        std::fs::write(root.join("beta.txt"), b"12345").unwrap();
        std::fs::write(root.join("Alpha.txt"), b"1").unwrap();
        std::os::unix::fs::symlink("beta.txt", root.join("link")).unwrap();

        let fd = open_root(&root).unwrap();
        let entries = read_listing(fd.as_fd(), b"/proj/").unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha dir", "zeta", "Alpha.txt", "beta.txt", "link"]);

        assert_eq!(entries[0].kind, ListingKind::Dir);
        assert_eq!(entries[0].href, "/proj/alpha%20dir/");
        assert_eq!(entries[3].kind, ListingKind::File);
        assert_eq!(entries[3].size, 5);
        assert_eq!(entries[3].href, "/proj/beta.txt");
        assert!(entries[3].modified > 0);
        assert_eq!(entries[4].kind, ListingKind::Symlink);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A symlink to a directory is reported as a symlink, never as the directory behind it.
    #[test]
    fn symlink_to_directory_is_listed_as_symlink() {
        let root = make_temp_dir("dirlink");
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();
        let fd = open_root(&root).unwrap();
        let entries = read_listing(fd.as_fd(), b"/").unwrap();
        let alias = entries.iter().find(|e| e.name == "alias").unwrap();
        assert_eq!(alias.kind, ListingKind::Symlink);
        assert_eq!(alias.href, "/alias");
        std::fs::remove_dir_all(&root).ok();
    }

    /// A non-UTF-8 name is shown lossily but its href carries the exact bytes.
    #[test]
    fn non_utf8_name_keeps_raw_bytes_in_href() {
        let root = make_temp_dir("rawname");
        std::fs::write(root.join(OsStr::from_bytes(b"caf\xe9")), b"x").unwrap();
        let fd = open_root(&root).unwrap();
        let entries = read_listing(fd.as_fd(), b"/").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "caf\u{fffd}");
        assert_eq!(entries[0].href, "/caf%E9");
        std::fs::remove_dir_all(&root).ok();
    }

    /// An empty directory lists as no entries.
    #[test]
    fn empty_directory_has_no_entries() {
        let root = make_temp_dir("empty");
        let fd = open_root(&root).unwrap();
        assert!(read_listing(fd.as_fd(), b"/").unwrap().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Hrefs are root-absolute and encode every byte with meaning in a URL, HTML, or a header.
    #[test]
    fn hrefs_are_root_absolute_and_encoded() {
        assert_eq!(
            entry_href(b"/", b"javascript:alert(1)", ListingKind::File),
            "/javascript%3Aalert%281%29"
        );
        assert_eq!(entry_href(b"/", b"a\"b", ListingKind::File), "/a%22b");
        assert_eq!(entry_href(b"/", b"x\r\ny", ListingKind::Dir), "/x%0D%0Ay/");
        assert_eq!(entry_href(b"/a b/", b"50%", ListingKind::File), "/a%20b/50%25");
        assert_eq!(entry_href(b"/a/", b"q?#", ListingKind::File), "/a/q%3F%23");
        // A directory path given without its slashes still yields a root-absolute href.
        assert_eq!(entry_href(b"a", b"b", ListingKind::File), "/a/b");
    }

    /// The JSON document carries the path and every documented entry field.
    #[test]
    fn json_has_path_and_entry_fields() {
        let entries = [entry("src", ListingKind::Dir), entry("a.txt", ListingKind::File)];
        let json: serde_json::Value =
            serde_json::from_slice(&render_json(b"/d/", &entries).unwrap()).unwrap();
        assert_eq!(json["path"], "/d/");
        assert_eq!(json["entries"][0]["name"], "src");
        assert_eq!(json["entries"][0]["href"], "/d/src/");
        assert_eq!(json["entries"][0]["kind"], "dir");
        assert_eq!(json["entries"][1]["kind"], "file");
        assert_eq!(json["entries"][1]["size"], 2048);
        assert_eq!(json["entries"][1]["modified"], 86_400);
    }

    /// Every kind serializes to its documented lowercase word.
    #[test]
    fn kinds_serialize_as_documented() {
        let cases = [
            (ListingKind::Dir, "dir"),
            (ListingKind::File, "file"),
            (ListingKind::Symlink, "symlink"),
            (ListingKind::Other, "other"),
        ];
        for (kind, expected) in cases {
            assert_eq!(serde_json::to_value(kind).unwrap(), expected);
        }
    }

    /// The HTML index links dirs and files, leaves symlinks and others as text, and shows
    /// size and time.
    #[test]
    fn html_links_only_dirs_and_files() {
        let entries = [
            entry("src", ListingKind::Dir),
            entry("a.txt", ListingKind::File),
            entry("link", ListingKind::Symlink),
            entry("pipe", ListingKind::Other),
        ];
        let html = String::from_utf8(render_html(b"/d/", &entries)).unwrap();
        assert!(html.contains("<h1>/d/</h1>"));
        assert!(html.contains("<a href=\"/d/src/\">src/</a>"));
        assert!(html.contains("<a href=\"/d/a.txt\">a.txt</a>"));
        assert!(html.contains("2.0 KiB"));
        assert!(html.contains("1970-01-02 00:00 UTC"));
        assert!(html.contains("link (symlink, not served)"));
        assert!(html.contains("pipe (special file, not served)"));
        assert!(!html.contains("href=\"/d/link"));
        assert!(!html.contains("href=\"/d/pipe"));
    }

    /// Names and the heading are escaped, so markup in a name is never live.
    #[test]
    fn html_escapes_names_and_heading() {
        let entries = [entry("<script>alert(1)</script>", ListingKind::File)];
        let html = String::from_utf8(render_html(b"/<b>&\"'/", &entries)).unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("<h1>/&lt;b&gt;&amp;&quot;&#39;/</h1>"));
    }

    /// The root has no parent link; a subdirectory links one level up.
    #[test]
    fn parent_link_is_absent_at_root_only() {
        assert_eq!(parent_href(b"/"), None);
        assert_eq!(parent_href(b""), None);
        assert_eq!(parent_href(b"/a/").as_deref(), Some("/"));
        assert_eq!(parent_href(b"/a b/c/").as_deref(), Some("/a%20b/"));
        let root_page = String::from_utf8(render_html(b"/", &[])).unwrap();
        assert!(!root_page.contains("Parent directory"));
        let sub_page = String::from_utf8(render_html(b"/a/b/", &[])).unwrap();
        assert!(sub_page.contains("<a href=\"/a/\">Parent directory</a>"));
    }

    /// Sizes are shown in the largest fitting binary unit.
    #[test]
    fn human_sizes_use_binary_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GiB");
        assert_eq!(human_size(u64::MAX), "16777216.0 TiB");
    }

    /// An out-of-range timestamp renders as a dash instead of panicking.
    #[test]
    fn out_of_range_time_renders_as_dash() {
        assert_eq!(format_modified(i64::MAX), "-");
        assert_eq!(format_modified(0), "1970-01-01 00:00 UTC");
    }
}
