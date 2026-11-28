/*
 * Purpose: Open a file or directory below the share root from an untrusted request path.
 * Role: The containment guarantee of the read share. Paired laptops can write anything into
 *       `backup_root` (symlinks, FIFOs, paths swapped mid-request), so containment is done by
 *       descriptor, never by path string: the decoded path is walked one segment at a time with
 *       `openat(O_NOFOLLOW)`, which refuses every symlink at every depth, and the caller is
 *       handed the final descriptor together with the `fstat` of that same descriptor. What was
 *       checked is what gets served; a swap between check and use cannot redirect the read.
 *       Nothing in this file opens anything for writing. Unix only (written for Linux).
 */

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;

/// Why a request path was not opened. Each variant maps onto one HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRejection {
    /// The path itself is malformed (400): an interior empty segment, a `.` or `..` segment,
    /// a NUL byte, or a broken percent escape.
    BadRequest,
    /// Nothing exists at the path (404).
    NotFound,
    /// Something exists but must not be served (403): a symlink anywhere along the path,
    /// an entry the daemon user may not open, or an entry that cannot be opened for reading.
    Forbidden,
}

/// What kind of object an opened descriptor refers to, from its `fstat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A directory; the caller may list it.
    Directory,
    /// A regular file; the caller may send its bytes.
    RegularFile,
    /// Anything else (FIFO, device, ...); the caller must not read from it.
    Other,
}

/// An entry opened below the share root, plus the facts `fstat` reported about it.
#[derive(Debug)]
pub struct OpenedEntry {
    /// Read-only descriptor of the entry. It was opened with `O_NONBLOCK`, which has no
    /// effect on regular files and directories and keeps a FIFO from blocking the open.
    pub fd: OwnedFd,
    /// Kind of the entry behind `fd`.
    pub kind: EntryKind,
    /// Size in bytes at open time (meaningful for regular files).
    pub size: u64,
    /// Last modification time, in whole seconds since the Unix epoch.
    pub modified_unix_secs: i64,
}

/// Returns the flags every descriptor in the walk is opened with.
///
/// # Returns
///
/// Read-only, never follow a symlink in the final component, never block (a FIFO with no
/// writer would otherwise hang the open), and never leak the descriptor into a child process.
fn walk_open_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

/// Opens the share root directory.
///
/// The root path comes from the host marker written by the operator, so it is trusted and
/// opened by path; everything below it is reached only through [`open_beneath`].
///
/// # Inputs
///
/// * `root` — absolute path of `backup_root`.
///
/// # Returns
///
/// A directory descriptor for the root, or the OS error (missing, not a directory, no access).
pub fn open_root(root: &Path) -> std::io::Result<OwnedFd> {
    // rustix::fs::open(path, flags, mode): open(2); returns an owned descriptor or an errno.
    // The mode is only consulted when creating a file, which these flags never do.
    let fd = rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(fd)
}

/// Opens the entry a request path names below `root` without following any symlink.
///
/// # Inputs
///
/// * `root` — directory descriptor of the share root (see [`open_root`]).
/// * `raw_path` — the request path exactly as received, still percent-encoded and without
///   its query string, for example `/Backr/2026-11-28_14-37-34/Cargo.toml`.
///
/// # Returns
///
/// * `Ok(entry)` — the opened descriptor with its kind, size, and modification time. The
///   empty path and `/` yield the root directory itself.
/// * `Err(OpenRejection)` — the path is malformed, names nothing, or names something that
///   must not be served.
pub fn open_beneath(root: BorrowedFd<'_>, raw_path: &[u8]) -> Result<OpenedEntry, OpenRejection> {
    let segments = decode_segments(raw_path)?;
    // Re-open the root rather than duplicating it: the result then has its own directory
    // read position, independent of the caller's descriptor.
    let mut current = open_child(root, b".")?;
    for segment in &segments {
        current = open_child(current.as_fd(), segment)?;
    }
    describe(current)
}

/// Decodes a raw request path into the directory entry names to walk.
///
/// Decoding happens before splitting on `/`, so an encoded slash (`%2F`) is a separator like
/// any other and no segment handed to `openat` can itself contain a slash.
///
/// # Inputs
///
/// * `raw_path` — percent-encoded request path bytes, without the query string.
///
/// # Returns
///
/// The decoded segments as raw bytes (names need not be UTF-8), or
/// [`OpenRejection::BadRequest`] for a broken escape or a disallowed segment.
fn decode_segments(raw_path: &[u8]) -> Result<Vec<Vec<u8>>, OpenRejection> {
    if !has_only_complete_escapes(raw_path) {
        return Err(OpenRejection::BadRequest);
    }
    // percent_decode(bytes): iterator over the bytes with every `%XX` replaced by its byte.
    let decoded: Vec<u8> = percent_encoding::percent_decode(raw_path).collect();

    let mut segments: Vec<&[u8]> = decoded.split(|byte| *byte == b'/').collect();
    // A leading slash and a trailing slash each produce one empty segment; those two are
    // not part of the name. Any empty segment left after this sits between two slashes.
    if segments.first().is_some_and(|segment| segment.is_empty()) {
        segments.remove(0);
    }
    if segments.last().is_some_and(|segment| segment.is_empty()) {
        segments.pop();
    }

    if segments.iter().any(|segment| !is_allowed_segment(segment)) {
        return Err(OpenRejection::BadRequest);
    }
    Ok(segments.into_iter().map(<[u8]>::to_vec).collect())
}

/// Checks that every `%` in a raw path starts a complete two-hex-digit escape.
///
/// # Inputs
///
/// * `raw_path` — percent-encoded request path bytes.
///
/// # Returns
///
/// `true` when all escapes are well formed (a literal percent sign must be sent as `%25`).
fn has_only_complete_escapes(raw_path: &[u8]) -> bool {
    let mut index = 0;
    while index < raw_path.len() {
        if raw_path[index] != b'%' {
            index += 1;
            continue;
        }
        let is_complete = raw_path
            .get(index + 1..index + 3)
            .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit));
        if !is_complete {
            return false;
        }
        index += 3;
    }
    true
}

/// Decides whether one decoded segment may be passed to `openat`.
///
/// # Inputs
///
/// * `segment` — one decoded path segment (it never contains `/`).
///
/// # Returns
///
/// `false` for an empty segment, `.`, `..`, or a segment containing a NUL byte.
fn is_allowed_segment(segment: &[u8]) -> bool {
    if segment.is_empty() || segment == b"." || segment == b".." {
        return false;
    }
    !segment.contains(&0)
}

/// Opens one directory entry relative to an already-open directory.
///
/// # Inputs
///
/// * `parent` — descriptor of the directory to look in.
/// * `name` — a single entry name (or `.` for the directory itself).
///
/// # Returns
///
/// The opened descriptor, or the rejection the OS error maps to.
fn open_child(parent: BorrowedFd<'_>, name: &[u8]) -> Result<OwnedFd, OpenRejection> {
    // rustix::fs::openat(dirfd, name, flags, mode): openat(2); resolves `name` relative to
    // `dirfd` and returns an owned descriptor or an errno. The mode is unused without O_CREAT.
    rustix::fs::openat(parent, name, walk_open_flags(), Mode::empty()).map_err(rejection_for)
}

/// Maps an `openat` failure onto a rejection.
///
/// # Inputs
///
/// * `errno` — the error `openat` returned.
///
/// # Returns
///
/// * `NotFound` — the name does not exist, a non-directory was used as a directory
///   (`ENOTDIR`), or the name is longer than the filesystem allows.
/// * `Forbidden` — everything else: `ELOOP` (the entry is a symlink, refused by
///   `O_NOFOLLOW`), `EACCES`, `ENXIO` (a socket), and any unexpected error, so an
///   unrecognised failure never turns into a served file.
fn rejection_for(errno: Errno) -> OpenRejection {
    if errno == Errno::NOENT || errno == Errno::NOTDIR || errno == Errno::NAMETOOLONG {
        return OpenRejection::NotFound;
    }
    OpenRejection::Forbidden
}

/// Builds the result for an opened descriptor from its own `fstat`.
///
/// # Inputs
///
/// * `fd` — the descriptor the walk ended on.
///
/// # Returns
///
/// The descriptor with its kind, size, and modification time; `Forbidden` if `fstat` fails.
fn describe(fd: OwnedFd) -> Result<OpenedEntry, OpenRejection> {
    // rustix::fs::fstat(fd): fstat(2) on the descriptor itself, so the answer describes
    // exactly the object that will be read, whatever its path now points at.
    let stat = rustix::fs::fstat(&fd).map_err(|_| OpenRejection::Forbidden)?;
    // FileType::from_raw_mode(mode): extracts the file type bits of `st_mode`.
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => EntryKind::Directory,
        FileType::RegularFile => EntryKind::RegularFile,
        _ => EntryKind::Other,
    };
    Ok(OpenedEntry {
        fd,
        kind,
        // A negative size cannot occur for a real file; treat it as empty rather than wrap.
        size: u64::try_from(stat.st_size).unwrap_or(0),
        modified_unix_secs: stat.st_mtime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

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
            "backr-safe-open-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Opens `raw_path` below the directory at `root`.
    ///
    /// # Inputs
    ///
    /// * `root` — path of the share root for this test.
    /// * `raw_path` — percent-encoded request path.
    ///
    /// # Returns
    ///
    /// Whatever [`open_beneath`] returns.
    fn open_in(root: &Path, raw_path: &[u8]) -> Result<OpenedEntry, OpenRejection> {
        let root_fd = open_root(root).unwrap();
        open_beneath(root_fd.as_fd(), raw_path)
    }

    /// Reads everything from an opened entry.
    ///
    /// # Inputs
    ///
    /// * `entry` — an opened regular file.
    ///
    /// # Returns
    ///
    /// The file's bytes.
    fn read_all(entry: OpenedEntry) -> Vec<u8> {
        let mut bytes = Vec::new();
        std::fs::File::from(entry.fd).read_to_end(&mut bytes).unwrap();
        bytes
    }

    /// Percent-encodes every non-alphanumeric byte of a name, as a strict client would.
    ///
    /// # Inputs
    ///
    /// * `name` — raw entry name bytes.
    ///
    /// # Returns
    ///
    /// The encoded name as bytes.
    fn encode(name: &[u8]) -> Vec<u8> {
        percent_encoding::percent_encode(name, percent_encoding::NON_ALPHANUMERIC)
            .to_string()
            .into_bytes()
    }

    /// Returns the rejection of an open that must fail.
    ///
    /// # Inputs
    ///
    /// * `root` — path of the share root for this test.
    /// * `raw_path` — percent-encoded request path expected to be rejected.
    ///
    /// # Returns
    ///
    /// The rejection; panics if the open succeeded.
    fn rejection_in(root: &Path, raw_path: &[u8]) -> OpenRejection {
        match open_in(root, raw_path) {
            Ok(entry) => panic!("expected a rejection, opened a {:?}", entry.kind),
            Err(rejection) => rejection,
        }
    }

    /// The empty path and `/` both open the root directory.
    #[test]
    fn empty_path_opens_the_root_directory() {
        let root = make_temp_dir("root");
        assert_eq!(open_in(&root, b"").unwrap().kind, EntryKind::Directory);
        assert_eq!(open_in(&root, b"/").unwrap().kind, EntryKind::Directory);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A nested regular file opens with its kind, size, modification time, and contents.
    #[test]
    fn nested_regular_file_opens() {
        let root = make_temp_dir("file");
        let snapshot = root.join("Backr").join("2026-11-28_14-37-34");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("Cargo.toml"), b"[workspace]\n").unwrap();

        let entry = open_in(&root, b"Backr/2026-11-28_14-37-34/Cargo.toml").unwrap();
        assert_eq!(entry.kind, EntryKind::RegularFile);
        assert_eq!(entry.size, 12);
        assert!(entry.modified_unix_secs > 0);
        assert_eq!(read_all(entry), b"[workspace]\n");

        // The same file with a leading slash, as it arrives in a request line.
        let entry = open_in(&root, b"/Backr/2026-11-28_14-37-34/Cargo.toml").unwrap();
        assert_eq!(entry.kind, EntryKind::RegularFile);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A directory whose name has a space and parentheses opens when percent-encoded.
    #[test]
    fn directory_with_space_and_parentheses_opens() {
        let root = make_temp_dir("space");
        std::fs::create_dir(root.join("Submissions (Copy)")).unwrap();
        let entry = open_in(&root, b"Submissions%20(Copy)/").unwrap();
        assert_eq!(entry.kind, EntryKind::Directory);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Awkward names, including a non-UTF-8 one, each open when percent-encoded.
    #[test]
    fn awkward_names_open_when_percent_encoded() {
        let root = make_temp_dir("names");
        let names: [&[u8]; 6] = [b"RC-Car.", b".claude", b"a#b", b"a?b", b"50%", b"caf\xe9"];
        for name in names {
            std::fs::write(root.join(OsStr::from_bytes(name)), name).unwrap();
            let entry = open_in(&root, &encode(name)).unwrap();
            assert_eq!(entry.kind, EntryKind::RegularFile, "name {name:?}");
            assert_eq!(read_all(entry), name, "name {name:?}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// An encoded slash is a separator like a literal one.
    #[test]
    fn encoded_slash_separates_segments() {
        let root = make_temp_dir("slash");
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::write(root.join("a").join("b"), b"x").unwrap();
        assert_eq!(open_in(&root, b"a%2Fb").unwrap().kind, EntryKind::RegularFile);
        assert_eq!(rejection_in(&root, b"a%2F%2Fb"), OpenRejection::BadRequest);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Traversal attempts, literal or percent-encoded, are bad requests.
    #[test]
    fn dot_dot_segments_are_bad_requests() {
        let root = make_temp_dir("dotdot");
        std::fs::create_dir(root.join("a")).unwrap();
        let attempts: [&[u8]; 6] = [
            b"../etc/passwd",
            b"a/%2e%2e/%2e%2e/etc/passwd",
            b"a/%2E%2E/",
            b"..",
            b"a/..",
            b"a/./b",
        ];
        for attempt in attempts {
            assert_eq!(rejection_in(&root, attempt), OpenRejection::BadRequest, "{attempt:?}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// A path containing an encoded NUL byte is rejected.
    #[test]
    fn nul_byte_is_a_bad_request() {
        let root = make_temp_dir("nul");
        std::fs::write(root.join("a"), b"x").unwrap();
        assert_eq!(rejection_in(&root, b"a%00"), OpenRejection::BadRequest);
        assert_eq!(rejection_in(&root, b"a%00/b"), OpenRejection::BadRequest);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A percent sign that does not start a two-hex-digit escape is rejected.
    #[test]
    fn broken_percent_escape_is_a_bad_request() {
        let root = make_temp_dir("escape");
        std::fs::write(root.join("50%"), b"x").unwrap();
        let attempts: [&[u8]; 4] = [b"50%", b"50%2", b"%zz", b"a%2"];
        for attempt in attempts {
            assert_eq!(rejection_in(&root, attempt), OpenRejection::BadRequest, "{attempt:?}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// A symlink pointing outside the root is forbidden, as is anything reached through it.
    #[test]
    fn symlink_pointing_outside_is_forbidden() {
        let root = make_temp_dir("escape-root");
        let outside = make_temp_dir("escape-outside");
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("file-link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("dir-link")).unwrap();

        assert_eq!(rejection_in(&root, b"file-link"), OpenRejection::Forbidden);
        assert_eq!(rejection_in(&root, b"dir-link"), OpenRejection::Forbidden);
        assert_eq!(rejection_in(&root, b"dir-link/"), OpenRejection::Forbidden);
        assert_eq!(rejection_in(&root, b"dir-link/secret.txt"), OpenRejection::Forbidden);
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    /// A symlink pointing at a file inside the root is forbidden too.
    #[test]
    fn symlink_pointing_inside_is_forbidden() {
        let root = make_temp_dir("inner-link");
        std::fs::write(root.join("real.txt"), b"data").unwrap();
        std::os::unix::fs::symlink("real.txt", root.join("link.txt")).unwrap();
        assert_eq!(rejection_in(&root, b"link.txt"), OpenRejection::Forbidden);
        assert_eq!(open_in(&root, b"real.txt").unwrap().kind, EntryKind::RegularFile);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A directory symlink in the middle of a path is forbidden.
    #[test]
    fn directory_symlink_mid_path_is_forbidden() {
        let root = make_temp_dir("mid-link");
        std::fs::create_dir_all(root.join("real").join("sub")).unwrap();
        std::fs::write(root.join("real").join("sub").join("file.txt"), b"data").unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        std::os::unix::fs::symlink("sub", root.join("real").join("sublink")).unwrap();

        assert_eq!(rejection_in(&root, b"link/sub/file.txt"), OpenRejection::Forbidden);
        assert_eq!(rejection_in(&root, b"real/sublink/file.txt"), OpenRejection::Forbidden);
        assert_eq!(
            open_in(&root, b"real/sub/file.txt").unwrap().kind,
            EntryKind::RegularFile
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A dangling symlink is forbidden, not "not found": the link itself exists.
    #[test]
    fn dangling_symlink_is_forbidden() {
        let root = make_temp_dir("dangling");
        std::os::unix::fs::symlink("nowhere", root.join("link")).unwrap();
        assert_eq!(rejection_in(&root, b"link"), OpenRejection::Forbidden);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A FIFO with no writer opens at once and reports a non-regular kind.
    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_opens_without_blocking_as_other() {
        let root = make_temp_dir("fifo");
        // rustix::fs::mknodat(dirfd, path, type, mode, dev): mknod(2); creates the FIFO.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            root.join("pipe"),
            FileType::Fifo,
            Mode::from_raw_mode(0o644),
            0,
        )
        .unwrap();

        let started = Instant::now();
        let entry = open_in(&root, b"pipe").unwrap();
        assert_eq!(entry.kind, EntryKind::Other);
        assert!(started.elapsed() < Duration::from_secs(2), "open must not block");
        std::fs::remove_dir_all(&root).ok();
    }

    /// A missing path is not-found at any depth, distinct from forbidden.
    #[test]
    fn missing_path_is_not_found() {
        let root = make_temp_dir("missing");
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("file.txt"), b"x").unwrap();
        assert_eq!(rejection_in(&root, b"nope"), OpenRejection::NotFound);
        assert_eq!(rejection_in(&root, b"dir/nope"), OpenRejection::NotFound);
        assert_eq!(rejection_in(&root, b"nope/deeper/still"), OpenRejection::NotFound);
        // A regular file used as a directory names nothing.
        assert_eq!(rejection_in(&root, b"file.txt/child"), OpenRejection::NotFound);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A file the daemon user may not read is forbidden.
    #[test]
    fn unreadable_file_is_forbidden() {
        use std::os::unix::fs::PermissionsExt;
        let root = make_temp_dir("mode000");
        let path = root.join("locked");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores file modes, so the scenario cannot be set up when running as root.
        if std::fs::File::open(&path).is_err() {
            assert_eq!(rejection_in(&root, b"locked"), OpenRejection::Forbidden);
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// `dir` and `dir/` open the same directory; an empty interior segment is rejected.
    #[test]
    fn trailing_slash_is_ignored_and_double_slash_rejected() {
        let root = make_temp_dir("slashes");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();

        let plain = open_in(&root, b"a").unwrap();
        let slashed = open_in(&root, b"a/").unwrap();
        assert_eq!(plain.kind, EntryKind::Directory);
        assert_eq!(slashed.kind, EntryKind::Directory);
        // Same inode on the same device means both descriptors are the same directory.
        let plain_stat = rustix::fs::fstat(&plain.fd).unwrap();
        let slashed_stat = rustix::fs::fstat(&slashed.fd).unwrap();
        assert_eq!(plain_stat.st_ino, slashed_stat.st_ino);
        assert_eq!(plain_stat.st_dev, slashed_stat.st_dev);

        assert_eq!(rejection_in(&root, b"a//b"), OpenRejection::BadRequest);
        assert_eq!(rejection_in(&root, b"//a"), OpenRejection::BadRequest);
        assert_eq!(rejection_in(&root, b"a//"), OpenRejection::BadRequest);
        assert_eq!(rejection_in(&root, b"//"), OpenRejection::BadRequest);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Opening a root that does not exist is an error for the caller to report.
    #[test]
    fn missing_root_fails_to_open() {
        let root = make_temp_dir("noroot");
        assert!(open_root(&root.join("absent")).is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Replaces `victim` forever, alternating a real file and a symlink to `outside_file`.
    ///
    /// # Inputs
    ///
    /// * `root` — share root holding the victim.
    /// * `outside_file` — file outside the root the symlink points at.
    /// * `stop` — set by the test to end the loop.
    ///
    /// # Returns
    ///
    /// Nothing; returns once `stop` is set.
    fn swap_victim_until_stopped(root: &Path, outside_file: &Path, stop: &AtomicBool) {
        let victim = root.join("victim");
        let staging = root.join("staging");
        while !stop.load(Ordering::Relaxed) {
            // rename(2) replaces the victim atomically, so it is always either the regular
            // file or the symlink, never absent.
            std::os::unix::fs::symlink(outside_file, &staging).unwrap();
            std::fs::rename(&staging, &victim).unwrap();
            std::fs::write(&staging, b"inside").unwrap();
            std::fs::rename(&staging, &victim).unwrap();
        }
    }

    /// Swap race: while another thread keeps replacing a file with a symlink to a file
    /// outside the root, no open ever yields the outside file's contents.
    #[test]
    fn swap_race_never_serves_the_outside_file() {
        let root = make_temp_dir("race-root");
        let outside = make_temp_dir("race-outside");
        let outside_file = outside.join("secret.txt");
        std::fs::write(&outside_file, b"OUTSIDE").unwrap();
        std::fs::write(root.join("victim"), b"inside").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let (root, outside_file, stop) = (root.clone(), outside_file.clone(), stop.clone());
            std::thread::spawn(move || swap_victim_until_stopped(&root, &outside_file, &stop))
        };

        let root_fd = open_root(&root).unwrap();
        let deadline = Instant::now() + Duration::from_millis(400);
        let (mut served, mut refused) = (0u32, 0u32);
        while Instant::now() < deadline {
            match open_beneath(root_fd.as_fd(), b"victim") {
                Ok(entry) => {
                    assert_eq!(entry.kind, EntryKind::RegularFile);
                    assert_eq!(read_all(entry), b"inside", "served bytes from outside the root");
                    served += 1;
                }
                Err(rejection) => {
                    assert_eq!(rejection, OpenRejection::Forbidden);
                    refused += 1;
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();

        assert!(served + refused > 0, "the open loop must have run");
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&outside).ok();
    }
}
