/*
 * Purpose: HTTP read client for a Backr read-only share (the host's opt-in snapshot server).
 * Role: Used by `backr share ls|get` (CLI) and by the client-side probe (`probe_read_share`,
 *       U6). It speaks plain HTTP/1.1 with `ureq`, straight to the host, bypassing the daemon
 *       and SSH (KTD8). Every response is checked for the `Server: backr-read-share/<version>`
 *       header (KTD10) so a different service on the port is reported as such instead of being
 *       parsed.
 *
 *  - `list_directory`  — fetches one directory as JSON (`ListingEntry` values).
 *  - `stream_file`     — streams a file to a sink, with an idle watchdog and a `Content-Length`
 *                        check.
 *  - `download_file`   — writes a file next to its destination under a temporary name and
 *                        renames it into place only once every byte has arrived.
 *  - `probe_read_share`— classifies an address as Backr share / no answer / something else.
 *
 * All calls block; async callers run them in `tokio::task::spawn_blocking`.
 */

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::http::{percent_encode_path, SERVER_PRODUCT};
use super::listing::ListingEntry;
use super::types::{ReadShareProbeResult, ReadShareProbeState};

/// Longest time `get` waits without receiving a single byte before giving up.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest time allowed for establishing the TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest listing document accepted, in bytes (a guard against a misbehaving server).
const MAX_LISTING_BYTES: u64 = 32 * 1024 * 1024;

/// Size of the pieces a download body is read in, in bytes.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Counter that keeps temporary download names unique within one process.
static PART_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Where a share listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareEndpoint {
    /// Host address or name (an IPv6 literal may be given with or without brackets).
    pub host: String,
    /// TCP port of the share.
    pub port: u16,
}

impl ShareEndpoint {
    /// Returns `<host>:<port>`, bracketing a bare IPv6 literal.
    pub fn authority(&self) -> String {
        let needs_brackets = self.host.contains(':') && !self.host.starts_with('[');
        if needs_brackets {
            return format!("[{}]:{}", self.host, self.port);
        }
        format!("{}:{}", self.host, self.port)
    }

    /// Builds the request URL for an already encoded, root-absolute URL path.
    fn url(&self, url_path: &str) -> String {
        format!("http://{}{url_path}", self.authority())
    }
}

/// Why a share request failed.
#[derive(Debug, Error)]
pub enum ShareClientError {
    /// Connection refused, timed out, or the host could not be found.
    #[error("no answer from {0} (the share may be off, the host may be offline, or it may use another port)")]
    NoAnswer(String),
    /// Something answered, but not with the Backr share's `Server` header.
    #[error("{0} is not a Backr read share")]
    NotBackrShare(String),
    /// The share refused the request's `Host` header (KTD12).
    #[error("host name not accepted, use the IP address")]
    HostNameNotAccepted,
    /// The path does not exist on the share (404).
    #[error("not found: {0}")]
    NotFound(String),
    /// The share is on but its backup storage is not available (503).
    #[error("the share is on, but the backup storage is not available (or the share is busy)")]
    Unavailable,
    /// Any other non-success status.
    #[error("the share answered {status} for {path}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// Request path.
        path: String,
    },
    /// The body ended early, was longer than announced, or the connection broke.
    #[error("download incomplete: got {received} of {expected} bytes ({detail})")]
    Incomplete {
        /// Bytes announced by `Content-Length`.
        expected: u64,
        /// Bytes actually received.
        received: u64,
        /// What went wrong.
        detail: String,
    },
    /// No bytes arrived for the idle limit.
    #[error("download stalled: no data for {0} seconds")]
    Idle(u64),
    /// The destination exists and overwriting was not requested.
    #[error("{} already exists (use --force to overwrite)", .0.display())]
    DestinationExists(PathBuf),
    /// The response could not be understood (bad JSON, missing `Content-Length`).
    #[error("unexpected response: {0}")]
    BadResponse(String),
    /// A local file operation failed.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
}

/// A directory as returned by the share's JSON listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListing {
    /// The listed directory's path for display, starting and ending with `/`.
    pub path: String,
    /// The directory's children, directories first, then by name.
    pub entries: Vec<ListingEntry>,
}

/// Encodes a user-typed remote path as a root-absolute URL path.
///
/// # Inputs
///
/// * `path` — path below the share root, with or without a leading `/`.
/// * `as_directory` — when true the result ends with `/` (needed to list a directory
///   without a redirect).
///
/// # Returns
///
/// The percent-encoded URL path, always starting with `/`.
pub fn encode_remote_path(path: &str, as_directory: bool) -> String {
    let trimmed = path.trim_start_matches('/');
    // percent_encode_path(bytes): same encoder the server uses for hrefs.
    let mut encoded = format!("/{}", percent_encode_path(trimmed.as_bytes()));
    if as_directory && !encoded.ends_with('/') {
        encoded.push('/');
    }
    encoded
}

/// Returns the file name `get` should write for a remote path: its final segment.
///
/// # Inputs
///
/// * `remote_path` — path as typed, e.g. `a/b/c.txt`.
///
/// # Returns
///
/// `Some("c.txt")`; `None` when the path ends in `/` or its last segment is empty, `.` or `..`.
pub fn default_local_name(remote_path: &str) -> Option<String> {
    if remote_path.ends_with('/') {
        return None;
    }
    let name = remote_path.rsplit('/').next().unwrap_or("");
    match name {
        "" | "." | ".." => None,
        other => Some(other.to_string()),
    }
}

/// Reports whether a `Server` header value identifies a Backr read share.
fn is_backr_server(value: &str) -> bool {
    value.starts_with(&format!("{SERVER_PRODUCT}/"))
}

/// Builds the agent used for every request: no proxy, a connect timeout, and the given
/// wait for response headers. There is deliberately no overall deadline.
fn build_agent(response_timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        // Share requests go straight to the LAN host, never through an environment proxy.
        .proxy(None)
        // Statuses are interpreted here (404, 403, 503 each get their own message).
        .http_status_as_error(false)
        // Never follow a redirect: a hostile answer must not steer this client to another
        // host. The redirect itself is handed back as an ordinary status.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(response_timeout))
        .build()
        .into()
}

/// Maps a transport-level `ureq` error to a share error.
fn map_transport_error(error: ureq::Error, endpoint: &ShareEndpoint) -> ShareClientError {
    match error {
        ureq::Error::Protocol(_) | ureq::Error::Http(_) => {
            ShareClientError::NotBackrShare(endpoint.authority())
        }
        _ => ShareClientError::NoAnswer(endpoint.authority()),
    }
}

/// Sends a GET and returns the response once it is known to come from a Backr share and to
/// have a success status.
///
/// # Inputs
///
/// * `endpoint` — the share.
/// * `url_path` — encoded, root-absolute path.
/// * `accept` — value of the `Accept` header.
/// * `response_timeout` — how long to wait for the response head.
///
/// # Returns
///
/// The 2xx response, or the error matching its status.
fn get_checked(
    endpoint: &ShareEndpoint,
    url_path: &str,
    accept: &str,
    response_timeout: Duration,
) -> Result<ureq::http::Response<ureq::Body>, ShareClientError> {
    let agent = build_agent(response_timeout);
    // Agent::get(url).header(..).call(): sends the request and returns the response head
    // plus a lazily read body; transport failures come back as `ureq::Error`.
    let response = agent
        .get(endpoint.url(url_path))
        .header("Accept", accept)
        .call()
        .map_err(|e| map_transport_error(e, endpoint))?;

    let from_backr = response
        .headers()
        .get("server")
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_backr_server);
    if !from_backr {
        return Err(ShareClientError::NotBackrShare(endpoint.authority()));
    }

    let status = response.status().as_u16();
    match status {
        200..=299 => Ok(response),
        403 if url_path == "/" => Err(ShareClientError::HostNameNotAccepted),
        404 => Err(ShareClientError::NotFound(url_path.to_string())),
        503 => Err(ShareClientError::Unavailable),
        _ => Err(ShareClientError::Status {
            status,
            path: url_path.to_string(),
        }),
    }
}

/// Lists one directory of a share.
///
/// # Inputs
///
/// * `endpoint` — the share.
/// * `url_path` — encoded directory path (see [`encode_remote_path`]; a trailing `/` avoids a
///   redirect).
/// * `timeout` — how long to wait for the response head.
///
/// # Returns
///
/// The parsed listing, or the error describing why it could not be fetched.
pub fn list_directory(
    endpoint: &ShareEndpoint,
    url_path: &str,
    timeout: Duration,
) -> Result<DirectoryListing, ShareClientError> {
    let response = get_checked(endpoint, url_path, "application/json", timeout)?;
    let mut body = Vec::new();
    // Body::into_reader(): a reader over the body; `take` caps what a server may send us.
    response
        .into_body()
        .into_reader()
        .take(MAX_LISTING_BYTES)
        .read_to_end(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|e| ShareClientError::BadResponse(format!("listing is not valid JSON: {e}")))
}

/// One message from the body-reading thread of [`stream_file`].
enum BodyEvent {
    /// A piece of the body.
    Chunk(Vec<u8>),
    /// The body ended cleanly.
    End,
    /// Reading failed.
    Failed(String),
}

/// Streams a file from a share into `sink`, verifying its length.
///
/// The body is read on a helper thread so that this thread can notice a server that has gone
/// silent: when no bytes arrive for `idle_timeout` the call fails, and the helper is left to
/// end when the connection closes.
///
/// # Inputs
///
/// * `endpoint` — the share.
/// * `url_path` — encoded file path.
/// * `idle_timeout` — longest silence tolerated (headers and body).
/// * `sink` — called with each piece of the body, in order.
///
/// # Returns
///
/// The number of bytes delivered, which equals `Content-Length`; otherwise an error. A sink
/// error aborts the transfer.
pub fn stream_file(
    endpoint: &ShareEndpoint,
    url_path: &str,
    idle_timeout: Duration,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64, ShareClientError> {
    let response = get_checked(endpoint, url_path, "*/*", idle_timeout)?;
    // The server always announces the length; without it a cut-off cannot be detected.
    let expected = response
        .body()
        .content_length()
        .ok_or_else(|| ShareClientError::BadResponse("missing Content-Length".to_string()))?;

    // Bounded channel: the reader thread cannot run far ahead of a slow sink.
    let (sender, receiver) = mpsc::sync_channel::<BodyEvent>(8);
    let mut reader = response.into_body().into_reader();
    std::thread::Builder::new()
        .name("backr-share-download".to_string())
        .spawn(move || {
            let mut buffer = vec![0u8; READ_CHUNK_BYTES];
            loop {
                let event = match reader.read(&mut buffer) {
                    Ok(0) => BodyEvent::End,
                    Ok(count) => BodyEvent::Chunk(buffer[..count].to_vec()),
                    Err(e) => BodyEvent::Failed(e.to_string()),
                };
                let finished = !matches!(event, BodyEvent::Chunk(_));
                // A closed receiver means the caller gave up; stop reading.
                if sender.send(event).is_err() || finished {
                    return;
                }
            }
        })?;

    let mut received: u64 = 0;
    loop {
        let event = receiver.recv_timeout(idle_timeout).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => ShareClientError::Idle(idle_timeout.as_secs()),
            mpsc::RecvTimeoutError::Disconnected => ShareClientError::Incomplete {
                expected,
                received,
                detail: "download thread ended unexpectedly".to_string(),
            },
        })?;
        match event {
            BodyEvent::Chunk(bytes) => {
                received += bytes.len() as u64;
                if received > expected {
                    return Err(ShareClientError::Incomplete {
                        expected,
                        received,
                        detail: "more data than announced".to_string(),
                    });
                }
                sink(&bytes)?;
            }
            BodyEvent::End if received == expected => return Ok(received),
            BodyEvent::End => {
                return Err(ShareClientError::Incomplete {
                    expected,
                    received,
                    detail: "connection closed early".to_string(),
                })
            }
            BodyEvent::Failed(detail) => {
                return Err(ShareClientError::Incomplete {
                    expected,
                    received,
                    detail,
                })
            }
        }
    }
}

/// Removes the temporary download name when dropped: after a failure the file is deleted,
/// after a rename the name is already gone, and after a hard link only the extra name goes.
struct PartFileGuard {
    /// Path of the temporary file.
    path: PathBuf,
}

impl Drop for PartFileGuard {
    /// Deletes the temporary name, ignoring "not found" (it may have been renamed away).
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// Reports whether anything (including a dangling symlink) exists at `path`.
fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Downloads a file from a share to `destination`.
///
/// The bytes go to a temporary file beside the destination; only when the byte count matches
/// `Content-Length` is it moved into place, so a failed or cut-off download leaves nothing at
/// the destination name. Without `force` an existing destination is never replaced (the final
/// step is an atomic hard link, so a file created meanwhile is not clobbered either).
///
/// # Inputs
///
/// * `endpoint` — the share.
/// * `url_path` — encoded file path.
/// * `destination` — final local path.
/// * `force` — allow replacing an existing file.
/// * `idle_timeout` — longest silence tolerated.
///
/// # Returns
///
/// The number of bytes written, or the error; the temporary file is removed on error.
pub fn download_file(
    endpoint: &ShareEndpoint,
    url_path: &str,
    destination: &Path,
    force: bool,
    idle_timeout: Duration,
) -> Result<u64, ShareClientError> {
    if !force && path_exists(destination) {
        return Err(ShareClientError::DestinationExists(destination.to_path_buf()));
    }
    let directory = destination.parent().filter(|p| !p.as_os_str().is_empty());
    let file_name = destination
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination has no file name"))?;
    let part_name = format!(
        ".{}.part-{}-{}",
        file_name.to_string_lossy(),
        std::process::id(),
        PART_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let part_path = match directory {
        Some(dir) => dir.join(part_name),
        None => PathBuf::from(part_name),
    };

    // create_new: never reuse or follow anything already at the temporary name.
    let mut part_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)?;
    let _guard = PartFileGuard {
        path: part_path.clone(),
    };

    let written = stream_file(endpoint, url_path, idle_timeout, &mut |bytes| {
        part_file.write_all(bytes)
    })?;
    part_file.flush()?;
    drop(part_file);

    install_part_file(&part_path, destination, force)?;
    Ok(written)
}

/// Moves a finished temporary file to its final name.
///
/// # Inputs
///
/// * `part_path` — the complete temporary file.
/// * `destination` — final path.
/// * `force` — replace an existing destination (rename); otherwise link without replacing.
///
/// # Returns
///
/// `Ok(())`; `DestinationExists` when `force` is off and the destination appeared.
fn install_part_file(
    part_path: &Path,
    destination: &Path,
    force: bool,
) -> Result<(), ShareClientError> {
    if force {
        std::fs::rename(part_path, destination)?;
        return Ok(());
    }
    // hard_link fails with AlreadyExists instead of replacing, which makes the no-overwrite
    // check and the install one atomic step. The caller's guard removes the temporary name afterwards.
    match std::fs::hard_link(part_path, destination) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Err(ShareClientError::DestinationExists(destination.to_path_buf()))
        }
        Err(_) if !path_exists(destination) => {
            // Filesystem without hard links: fall back to a plain rename.
            std::fs::rename(part_path, destination)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Classifies the service at `host:port` with `HEAD /`.
///
/// # Inputs
///
/// * `host` — host address of the share.
/// * `port` — share port.
/// * `timeout` — overall deadline for the probe.
///
/// # Returns
///
/// The probed address and `BackrShare` (the `Server` header identifies one, whatever the
/// status), `NoAnswer` (refused, timed out, unreachable), or `SomethingElse` (something
/// answered without the header, or not in HTTP).
pub fn probe_read_share(host: &str, port: u16, timeout: Duration) -> ReadShareProbeResult {
    let endpoint = ShareEndpoint {
        host: host.to_string(),
        port,
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into();
    // Agent::head(url).call(): sends HEAD and returns the response head, no body.
    let state = match agent.head(endpoint.url("/")).call() {
        Ok(response) => {
            let from_backr = response
                .headers()
                .get("server")
                .and_then(|v| v.to_str().ok())
                .is_some_and(is_backr_server);
            if from_backr {
                ReadShareProbeState::BackrShare
            } else {
                ReadShareProbeState::SomethingElse
            }
        }
        Err(ureq::Error::Protocol(_)) | Err(ureq::Error::Http(_)) => {
            ReadShareProbeState::SomethingElse
        }
        Err(_) => ReadShareProbeState::NoAnswer,
    };
    ReadShareProbeResult {
        address: endpoint.authority(),
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_share::http::server_header_value;
    use crate::read_share::server::{
        start_read_share_server, ReadShareServerConfig, ReadShareServerHandle,
    };
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::Instant;

    /// Counter that keeps temp directory names unique within one test process.
    static TEMP_DIR_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A running server over a temp root, plus a separate temp directory for downloads.
    struct Fixture {
        /// Share root served by the server.
        root: PathBuf,
        /// Local directory downloads are written to.
        out: PathBuf,
        /// The running server.
        server: ReadShareServerHandle,
    }

    impl Fixture {
        /// Starts a server on an ephemeral port over fresh temp directories.
        fn new(label: &str) -> Self {
            let unique = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "backr-share-client-{label}-{}-{unique}",
                std::process::id()
            ));
            let root = base.join("root");
            let out = base.join("out");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            let server = start_read_share_server(
                &root,
                0,
                Arc::new(|| true),
                ReadShareServerConfig {
                    accept_poll_interval: Duration::from_millis(5),
                    ..ReadShareServerConfig::default()
                },
            )
            .unwrap();
            Self { root, out, server }
        }

        /// Returns the endpoint of the running server on loopback.
        fn endpoint(&self) -> ShareEndpoint {
            ShareEndpoint {
                host: "127.0.0.1".to_string(),
                port: self.server.port(),
            }
        }
    }

    impl Drop for Fixture {
        /// Stops the server and removes the temp directories.
        fn drop(&mut self) {
            self.server.stop();
            if let Some(base) = self.root.parent() {
                std::fs::remove_dir_all(base).ok();
            }
        }
    }

    /// Starts a one-connection fake server that replays `reply` and then optionally stalls.
    ///
    /// # Inputs
    ///
    /// * `reply` — raw bytes to send after reading the request head.
    /// * `hold` — how long to keep the connection open afterwards.
    ///
    /// # Returns
    ///
    /// The port it listens on.
    fn fake_server(reply: Vec<u8>, hold: Duration) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            drain_request_head(&mut stream);
            stream.write_all(&reply).ok();
            stream.flush().ok();
            std::thread::sleep(hold);
        });
        port
    }

    /// Reads from `stream` until the blank line that ends a request head.
    fn drain_request_head(stream: &mut TcpStream) {
        let mut seen = Vec::new();
        let mut byte = [0u8; 1];
        while !seen.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => seen.push(byte[0]),
                _ => return,
            }
        }
    }

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Listing `/` returns the project names.
    #[test]
    fn lists_root_projects() {
        let fx = Fixture::new("list");
        std::fs::create_dir(fx.root.join("alpha")).unwrap();
        std::fs::create_dir(fx.root.join("beta")).unwrap();
        let listing = list_directory(&fx.endpoint(), "/", TIMEOUT).unwrap();
        let names: Vec<_> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert_eq!(listing.path, "/");
    }

    /// A fetched file is byte-identical to its source.
    #[test]
    fn downloads_identical_bytes() {
        let fx = Fixture::new("bytes");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(fx.root.join("data.bin"), &data).unwrap();
        let dest = fx.out.join("data.bin");
        let written =
            download_file(&fx.endpoint(), "/data.bin", &dest, false, TIMEOUT).unwrap();
        assert_eq!(written, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(&fx.out).unwrap().count(), 1);
    }

    /// Names with a space, `#`, `?` and `%` are fetched by following their `href`.
    #[test]
    fn follows_href_for_awkward_names() {
        let fx = Fixture::new("names");
        let names = ["a b.txt", "h#sh.txt", "q?.txt", "p%41.txt"];
        for name in names {
            std::fs::write(fx.root.join(name), name).unwrap();
        }
        let listing = list_directory(&fx.endpoint(), "/", TIMEOUT).unwrap();
        assert_eq!(listing.entries.len(), names.len());
        for entry in &listing.entries {
            let dest = fx.out.join(format!("got-{}", entry.name.replace('/', "_")));
            download_file(&fx.endpoint(), &entry.href, &dest, false, TIMEOUT).unwrap();
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), entry.name);
        }
    }

    /// `encode_remote_path` produces paths the server decodes back to the same name.
    #[test]
    fn encoded_user_path_round_trips() {
        let fx = Fixture::new("encode");
        std::fs::create_dir(fx.root.join("my proj")).unwrap();
        std::fs::write(fx.root.join("my proj").join("100%.txt"), "ok").unwrap();
        let listing =
            list_directory(&fx.endpoint(), &encode_remote_path("my proj", true), TIMEOUT).unwrap();
        assert_eq!(listing.entries[0].name, "100%.txt");
        let dest = fx.out.join("x");
        download_file(
            &fx.endpoint(),
            &encode_remote_path("/my proj/100%.txt", false),
            &dest,
            false,
            TIMEOUT,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(dest).unwrap(), "ok");
    }

    /// A 404 surfaces as a not-found error naming the path.
    #[test]
    fn missing_path_is_not_found() {
        let fx = Fixture::new("notfound");
        let err = list_directory(&fx.endpoint(), "/nope/", TIMEOUT).unwrap_err();
        assert!(matches!(&err, ShareClientError::NotFound(p) if p == "/nope/"), "{err:?}");
        assert!(err.to_string().contains("/nope/"));
    }

    /// A connection refused surfaces as "no answer".
    #[test]
    fn refused_connection_is_no_answer() {
        // Bind then drop to obtain a port nothing listens on.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let endpoint = ShareEndpoint {
            host: "127.0.0.1".into(),
            port,
        };
        let err = list_directory(&endpoint, "/", TIMEOUT).unwrap_err();
        assert!(matches!(err, ShareClientError::NoAnswer(_)), "{err:?}");
        assert_eq!(
            probe_read_share("127.0.0.1", port, TIMEOUT).state,
            ReadShareProbeState::NoAnswer
        );
    }

    /// A response lacking the Backr `Server` header surfaces as "not a Backr share".
    #[test]
    fn foreign_server_is_not_a_share() {
        let reply = b"HTTP/1.1 200 OK\r\nServer: nginx\r\nContent-Length: 2\r\n\r\n[]".to_vec();
        let port = fake_server(reply, Duration::from_millis(200));
        let endpoint = ShareEndpoint {
            host: "127.0.0.1".into(),
            port,
        };
        let err = list_directory(&endpoint, "/", TIMEOUT).unwrap_err();
        assert!(matches!(err, ShareClientError::NotBackrShare(_)), "{err:?}");
    }

    /// A body shorter than `Content-Length` is an error and leaves no file behind.
    #[test]
    fn short_body_fails_and_leaves_nothing() {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nServer: {}\r\nContent-Length: 100\r\n\r\nonly ten b",
            server_header_value()
        );
        let port = fake_server(reply.into_bytes(), Duration::ZERO);
        let endpoint = ShareEndpoint {
            host: "127.0.0.1".into(),
            port,
        };
        let out = std::env::temp_dir().join(format!("backr-share-short-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        let dest = out.join("f.txt");
        let err = download_file(&endpoint, "/f.txt", &dest, false, TIMEOUT).unwrap_err();
        assert!(matches!(err, ShareClientError::Incomplete { .. }), "{err:?}");
        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "temp file left behind");
        std::fs::remove_dir_all(&out).ok();
    }

    /// An existing destination is left unchanged without force and replaced with it.
    #[test]
    fn existing_destination_needs_force() {
        let fx = Fixture::new("force");
        std::fs::write(fx.root.join("f.txt"), "new").unwrap();
        let dest = fx.out.join("f.txt");
        std::fs::write(&dest, "old").unwrap();
        let err = download_file(&fx.endpoint(), "/f.txt", &dest, false, TIMEOUT).unwrap_err();
        assert!(matches!(err, ShareClientError::DestinationExists(_)), "{err:?}");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
        download_file(&fx.endpoint(), "/f.txt", &dest, true, TIMEOUT).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
        assert_eq!(std::fs::read_dir(&fx.out).unwrap().count(), 1);
    }

    /// A target path `a/b/c.txt` writes `c.txt`; directory-like paths have no name.
    #[test]
    fn local_name_is_final_segment() {
        assert_eq!(default_local_name("a/b/c.txt").as_deref(), Some("c.txt"));
        assert_eq!(default_local_name("c.txt").as_deref(), Some("c.txt"));
        assert_eq!(default_local_name("a/b/"), None);
        assert_eq!(default_local_name("a/.."), None);
        assert_eq!(default_local_name(""), None);
    }

    /// A server that sends half a file and goes silent fails the download within the idle limit.
    #[test]
    fn stalled_download_fails_within_idle_limit() {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nServer: {}\r\nContent-Length: 1000\r\n\r\nhalf",
            server_header_value()
        );
        let port = fake_server(reply.into_bytes(), Duration::from_secs(3));
        let endpoint = ShareEndpoint {
            host: "127.0.0.1".into(),
            port,
        };
        let started = Instant::now();
        let err = stream_file(&endpoint, "/f", Duration::from_millis(300), &mut |_| Ok(()))
            .unwrap_err();
        assert!(matches!(err, ShareClientError::Idle(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// The probe recognizes a running share and a different service.
    #[test]
    fn probe_classifies_share_and_other_service() {
        let fx = Fixture::new("probe");
        let found = probe_read_share("127.0.0.1", fx.server.port(), TIMEOUT);
        assert_eq!(found.state, ReadShareProbeState::BackrShare);
        assert_eq!(found.address, format!("127.0.0.1:{}", fx.server.port()));

        let reply = b"HTTP/1.1 200 OK\r\nServer: nginx\r\nContent-Length: 0\r\n\r\n".to_vec();
        let port = fake_server(reply, Duration::from_millis(200));
        assert_eq!(
            probe_read_share("127.0.0.1", port, TIMEOUT).state,
            ReadShareProbeState::SomethingElse
        );
    }

    /// An IPv6 literal is bracketed in the authority.
    #[test]
    fn authority_brackets_ipv6() {
        let endpoint = ShareEndpoint {
            host: "fe80::1".into(),
            port: 22257,
        };
        assert_eq!(endpoint.authority(), "[fe80::1]:22257");
    }
}
