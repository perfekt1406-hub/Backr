/*
 * Purpose: The read share's HTTP server: accept loop, per-connection request handling, and the
 *          start/stop handle the daemon controller holds.
 * Role: A small purpose-built server on `std::net::TcpListener` so that every socket is owned
 *       here: the request head has a size and time limit, every chunk written has a wall-clock
 *       deadline that also catches trickling readers, connections are capped in total and per
 *       peer, and stop closes the port before it returns without waiting for transfers.
 *       The server is read-only by construction: the method check is the first thing a parsed
 *       request hits, request bodies are never read, and no code path here opens, creates,
 *       removes, or renames anything for writing. Paths are resolved only through
 *       `safe_open` (descriptor walk, no symlinks), and the root is re-opened on every request.
 *       Unix only, like `safe_open`.
 */

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::BackrError;
use crate::pairing::discovery::hostname_short;

use super::http::{
    is_host_allowed, parse_request_head, percent_encode_path, render_response_head, HeadParse,
    HostHeader, Method, RequestHead, ResponseHead, Status,
};
use super::listing::{read_listing, render_html, render_json};
use super::safe_open::{open_beneath, open_root, EntryKind, OpenRejection, OpenedEntry};

/// Longest single blocking socket call. Deadlines and the stop flag are re-checked at least
/// this often, so a stalled peer cannot hide either from the serving thread.
const IO_POLL_SLICE: Duration = Duration::from_millis(100);

/// Content type of error bodies and redirect bodies.
const TEXT_PLAIN: &str = "text/plain; charset=utf-8";

/// Reports whether the backup storage is currently available (see KTD11: the root was a mount
/// point when the share was enabled and still is, or it never was one). Injected by the
/// controller so tests can fake a vanished mount.
pub type StorageCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Limits of a read-share server. The defaults are the production values; tests shrink them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadShareServerConfig {
    /// Most connections served at once, over all peers; one more gets 503.
    pub max_connections: usize,
    /// Most connections served at once for one peer address; one more gets 503.
    pub max_connections_per_peer: usize,
    /// Wall-clock time allowed for writing one chunk, across partial writes.
    pub chunk_deadline: Duration,
    /// Wall-clock time allowed for receiving the complete request head.
    pub head_deadline: Duration,
    /// Largest request head accepted, in bytes.
    pub max_head_bytes: usize,
    /// Size of the pieces a response body is written in, in bytes.
    pub chunk_size: usize,
    /// Pause between two polls of the non-blocking listener when nothing is waiting; also
    /// the longest `stop` waits for the accept thread.
    pub accept_poll_interval: Duration,
}

impl Default for ReadShareServerConfig {
    /// Returns the production limits: 16 connections, 4 per peer, 15 s per 64 KiB chunk,
    /// 5 s and 8 KiB for the request head, and a 100 ms accept poll.
    fn default() -> Self {
        Self {
            max_connections: 16,
            max_connections_per_peer: 4,
            chunk_deadline: Duration::from_secs(15),
            head_deadline: Duration::from_secs(5),
            max_head_bytes: 8 * 1024,
            chunk_size: 64 * 1024,
            accept_poll_interval: Duration::from_millis(100),
        }
    }
}

/// Connections currently being served, in total and per peer address.
#[derive(Debug, Default)]
struct ConnectionTable {
    /// Number of connections being served.
    total: usize,
    /// Number of connections being served for each peer; an address is removed at zero.
    per_peer: HashMap<IpAddr, usize>,
}

/// State shared by the accept thread, every connection thread, and the handle.
struct Shared {
    /// Path of `backup_root`; re-opened on every request.
    root: PathBuf,
    /// Injected storage availability check.
    storage_available: StorageCheck,
    /// Limits this server runs with.
    config: ReadShareServerConfig,
    /// This machine's short hostname, resolved once at start for the `Host` allow-list.
    hostname: String,
    /// Set by `stop`; ends the accept loop and every transfer at its next check.
    stop: AtomicBool,
    /// Connection counts behind a plain `std` mutex held only for a counter update.
    connections: Mutex<ConnectionTable>,
}

impl Shared {
    /// Locks the connection table.
    ///
    /// # Returns
    ///
    /// The guard. A poisoned lock is recovered: the table holds only counters, which are
    /// consistent after any panic because each update is a single step.
    fn lock_connections(&self) -> MutexGuard<'_, ConnectionTable> {
        self.connections.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reports whether `stop` has been requested.
    ///
    /// # Returns
    ///
    /// `true` once the handle's `stop` has set the flag.
    fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// One counted connection; dropping it gives the slot back.
struct ConnectionSlot {
    /// The server whose table holds the count.
    shared: Arc<Shared>,
    /// Peer address the slot is counted under.
    peer: IpAddr,
}

impl ConnectionSlot {
    /// Takes a slot for a new connection if both caps allow it.
    ///
    /// # Inputs
    ///
    /// * `shared` — the server state holding the table and the caps.
    /// * `peer` — address of the connecting peer.
    ///
    /// # Returns
    ///
    /// The slot, or `None` when the total cap or this peer's cap is already reached.
    fn acquire(shared: &Arc<Shared>, peer: IpAddr) -> Option<Self> {
        let mut table = shared.lock_connections();
        let for_peer = table.per_peer.get(&peer).copied().unwrap_or(0);
        if table.total >= shared.config.max_connections
            || for_peer >= shared.config.max_connections_per_peer
        {
            return None;
        }
        table.total += 1;
        table.per_peer.insert(peer, for_peer + 1);
        drop(table);
        Some(Self {
            shared: Arc::clone(shared),
            peer,
        })
    }
}

impl Drop for ConnectionSlot {
    /// Returns the slot: decrements the total and the peer's count.
    fn drop(&mut self) {
        let mut table = self.shared.lock_connections();
        table.total = table.total.saturating_sub(1);
        let remaining = table.per_peer.get(&self.peer).copied().unwrap_or(0).saturating_sub(1);
        if remaining == 0 {
            table.per_peer.remove(&self.peer);
            return;
        }
        table.per_peer.insert(self.peer, remaining);
    }
}

/// A running read-share server. Dropping the handle stops the server.
pub struct ReadShareServerHandle {
    /// Port the listener is bound to (the real one when port 0 was requested).
    port: u16,
    /// State shared with the server's threads.
    shared: Arc<Shared>,
    /// The accept thread; `None` once `stop` has joined it.
    accept_thread: Option<JoinHandle<()>>,
}

impl ReadShareServerHandle {
    /// Returns the bound port.
    ///
    /// # Returns
    ///
    /// The TCP port the server listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns how many connections are being served right now.
    ///
    /// # Returns
    ///
    /// The number of connections holding a slot, including ones still finishing after `stop`.
    pub fn active_connections(&self) -> usize {
        self.shared.lock_connections().total
    }

    /// Stops the server and closes the port.
    ///
    /// Sets the stop flag and joins the accept thread, which owns the listener, so the port
    /// is closed when this returns (within one accept poll interval). Transfers in progress
    /// are not waited for; each ends at its next stop-flag check, at most one chunk deadline
    /// later. Calling it again does nothing.
    ///
    /// # Returns
    ///
    /// Nothing.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let Some(accept_thread) = self.accept_thread.take() else {
            return;
        };
        if accept_thread.join().is_err() {
            // The listener is dropped during unwinding, so the port is closed either way.
            tracing::error!("read share: the accept thread panicked");
        }
    }
}

impl Drop for ReadShareServerHandle {
    /// Stops the server if `stop` was not called.
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for ReadShareServerHandle {
    /// Formats the handle as its port and whether it is still running.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadShareServerHandle")
            .field("port", &self.port)
            .field("running", &self.accept_thread.is_some())
            .finish()
    }
}

/// Decides whether a peer may be answered at all.
///
/// # Inputs
///
/// * `peer` — the address the connection came from.
///
/// # Returns
///
/// `true` for IPv4 private (RFC 1918), link-local (169.254/16), and loopback addresses;
/// `false` for every other address, including shared address space (100.64/10), public
/// addresses, and all of IPv6 (the server binds IPv4 only).
pub fn is_peer_allowed(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(address) => {
            address.is_private() || address.is_link_local() || address.is_loopback()
        }
        IpAddr::V6(_) => false,
    }
}

/// Starts a read-share server.
///
/// # Inputs
///
/// * `root` — path of `backup_root`; it need not exist (requests then get 503).
/// * `port` — TCP port to bind on all IPv4 interfaces; 0 lets the OS pick one.
/// * `storage_available` — returns whether the backup storage is available; consulted on
///   every request, and `false` yields 503.
/// * `config` — connection caps, deadlines, and sizes.
///
/// # Returns
///
/// A handle exposing the bound port and `stop`; `Err(BackrError::Io)` when the port cannot
/// be bound or the accept thread cannot be started (nothing is left listening then).
pub fn start_read_share_server(
    root: &Path,
    port: u16,
    storage_available: StorageCheck,
    config: ReadShareServerConfig,
) -> Result<ReadShareServerHandle, BackrError> {
    // TcpListener::bind(addr): creates, binds, and listens; on Unix it sets SO_REUSEADDR, so
    // a restart can re-bind while connections of the previous server are still closing.
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
    let bound_port = listener.local_addr()?.port();
    // Non-blocking accept: the loop polls so that it can notice the stop flag by itself.
    listener.set_nonblocking(true)?;

    let shared = Arc::new(Shared {
        root: root.to_path_buf(),
        storage_available,
        config,
        // hostname_short(): this machine's short hostname (runs `hostname -s` once).
        hostname: hostname_short(),
        stop: AtomicBool::new(false),
        connections: Mutex::new(ConnectionTable::default()),
    });

    let accept_shared = Arc::clone(&shared);
    // The accept thread owns the listener, so joining it is what closes the port.
    let accept_thread = std::thread::Builder::new()
        .name("backr-read-share-accept".to_string())
        .spawn(move || run_accept_loop(listener, accept_shared))?;

    Ok(ReadShareServerHandle {
        port: bound_port,
        shared,
        accept_thread: Some(accept_thread),
    })
}

/// Accepts connections until the stop flag is set, then stops listening and drops the listener.
///
/// # Inputs
///
/// * `listener` — the bound, non-blocking listener (owned, closed on return).
/// * `shared` — the server state.
///
/// # Returns
///
/// Nothing; returns once `stop` has been requested.
fn run_accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    accept_until_stopped(&listener, &shared);
    stop_listening(&listener);
}

/// Makes the listening socket refuse new connections at once.
///
/// Closing the descriptor is normally enough, but a child process the daemon forks at that
/// very moment holds a copy of it until its `exec`, and the kernel keeps accepting on the
/// port for that long. `shutdown` acts on the socket itself, whoever else holds it, so the
/// port is closed when `stop` returns regardless (and it can be re-bound immediately).
///
/// # Inputs
///
/// * `listener` — the listener about to be dropped.
///
/// # Returns
///
/// Nothing. A failure is logged and ignored: platforms that reject `shutdown` on a
/// listening socket still close the port when the descriptor is dropped.
fn stop_listening(listener: &TcpListener) {
    // rustix::net::shutdown(fd, how): shutdown(2); on a listening socket Linux leaves the
    // LISTEN state, so later connection attempts are refused.
    if let Err(error) = rustix::net::shutdown(listener, rustix::net::Shutdown::Both) {
        tracing::debug!("read share: shutdown of the listening socket failed: {error}");
    }
}

/// Polls the listener for connections until the stop flag is set.
///
/// # Inputs
///
/// * `listener` — the bound, non-blocking listener.
/// * `shared` — the server state.
///
/// # Returns
///
/// Nothing; returns once `stop` has been requested.
fn accept_until_stopped(listener: &TcpListener, shared: &Arc<Shared>) {
    while !shared.is_stopping() {
        match listener.accept() {
            Ok((stream, peer)) => admit_connection(stream, peer.ip(), shared),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(shared.config.accept_poll_interval);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                // For example the process is out of descriptors; back off instead of spinning.
                tracing::warn!("read share: accept failed: {error}");
                std::thread::sleep(shared.config.accept_poll_interval);
            }
        }
    }
}

/// Applies the peer rule and the connection caps, then hands the connection to its own thread.
///
/// # Inputs
///
/// * `stream` — the accepted connection.
/// * `peer` — address it came from.
/// * `shared` — the server state.
///
/// # Returns
///
/// Nothing. A disallowed peer is closed without a reply; a connection over a cap gets 503.
fn admit_connection(stream: TcpStream, peer: IpAddr, shared: &Arc<Shared>) {
    if !is_peer_allowed(peer) {
        // Dropping the stream closes it; the peer learns nothing about the service.
        return;
    }
    // Some platforms hand out accepted sockets that inherit the listener's non-blocking mode.
    if let Err(error) = stream.set_nonblocking(false) {
        tracing::debug!("read share: could not configure connection from {peer}: {error}");
        return;
    }
    let Some(slot) = ConnectionSlot::acquire(shared, peer) else {
        refuse_over_capacity(stream, shared);
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("backr-read-share-conn".to_string())
        .spawn(move || serve_connection(stream, slot));
    if let Err(error) = spawned {
        // The closure was dropped with the error, which closed the stream and freed the slot.
        tracing::warn!("read share: could not start a connection thread: {error}");
    }
}

/// Answers a connection that exceeds a cap with 503, from the accept thread.
///
/// # Inputs
///
/// * `stream` — the accepted connection (closed on return).
/// * `shared` — the server state.
///
/// # Returns
///
/// Nothing. The reply is a few hundred bytes into an empty send buffer, bounded by one
/// poll slice, so the accept loop is not held up.
fn refuse_over_capacity(mut stream: TcpStream, shared: &Shared) {
    let response = error_response(Status::ServiceUnavailable, "Too many connections; try again.");
    let Body::Bytes(body) = &response.body else {
        return;
    };
    let mut bytes = render_response_head(&response.head);
    bytes.extend_from_slice(body);
    let deadline = shared.config.chunk_deadline.min(IO_POLL_SLICE);
    if let Err(error) = write_with_deadline(&mut stream, &bytes, deadline, &shared.stop) {
        tracing::debug!("read share: could not send the over-capacity reply: {error}");
    }
    close_connection(&stream);
}

/// Serves one connection on its own thread: one request, one response, then close.
///
/// # Inputs
///
/// * `stream` — the accepted connection.
/// * `slot` — the connection's counted slot.
///
/// # Returns
///
/// Nothing.
fn serve_connection(mut stream: TcpStream, slot: ConnectionSlot) {
    let shared = Arc::clone(&slot.shared);
    if let Err(error) = handle_request(&mut stream, &shared) {
        tracing::debug!("read share: connection from {} ended early: {error}", slot.peer);
    }
    // Free the slot before the peer can observe the close, so a client that sends its next
    // request the moment this one ends is never counted against its own finished request.
    drop(slot);
    close_connection(&stream);
}

/// Closes the sending side of a connection.
///
/// # Inputs
///
/// * `stream` — the connection; the descriptor itself is closed when the caller drops it.
///
/// # Returns
///
/// Nothing. A failure only means the peer is already gone, which is logged and ignored.
fn close_connection(stream: &TcpStream) {
    // shutdown(Write): sends FIN after the queued response bytes.
    if let Err(error) = stream.shutdown(Shutdown::Write) {
        tracing::trace!("read share: shutdown on a closed connection: {error}");
    }
}

/// What reading the request head produced.
enum HeadOutcome {
    /// A complete, well-formed head.
    Parsed(RequestHead),
    /// The head is unusable; answer with this status and message.
    Reject(Status, &'static str),
    /// Nothing usable arrived in time, or the peer went away; close without a reply.
    Close,
}

/// A response ready to be sent.
struct Response {
    /// Status and headers.
    head: ResponseHead,
    /// Body source.
    body: Body,
}

/// Where a response body comes from.
enum Body {
    /// A body held in memory (listing, error text, or nothing).
    Bytes(Vec<u8>),
    /// A regular file streamed from the descriptor the walk returned.
    File {
        /// The opened file.
        file: File,
        /// The length announced in `Content-Length`: its size when it was opened.
        length: u64,
    },
}

/// Reads one request and sends its response.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `shared` — the server state.
///
/// # Returns
///
/// `Ok(())` when a response was sent in full or the connection was closed without one;
/// `Err` when sending ended early (deadline missed, stop requested, peer gone, file shrank).
fn handle_request(stream: &mut TcpStream, shared: &Shared) -> std::io::Result<()> {
    let (response, include_body) = match read_request_head(stream, shared) {
        HeadOutcome::Close => return Ok(()),
        HeadOutcome::Reject(status, message) => (error_response(status, message), true),
        HeadOutcome::Parsed(head) => (build_response(&head, shared), head.method != Method::Head),
    };
    send_response(stream, response, include_body, shared)
}

/// Reads from the connection until the request head is complete, too large, or too late.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `shared` — the server state (head size limit, head deadline, stop flag).
///
/// # Returns
///
/// The parsed head; a rejection (400 for a malformed head, 431 for one over the size
/// limit); or `Close` when the deadline passed, stop was requested, or the peer closed.
/// At most `max_head_bytes` are ever read, so a request body is never consumed.
fn read_request_head(stream: &mut TcpStream, shared: &Shared) -> HeadOutcome {
    let started = Instant::now();
    let mut buffer = vec![0u8; shared.config.max_head_bytes];
    let mut filled = 0;
    loop {
        // parse_request_head(bytes): Complete(facts), Partial (need more), or Invalid.
        match parse_request_head(&buffer[..filled]) {
            HeadParse::Complete(head) => return HeadOutcome::Parsed(head),
            HeadParse::Invalid => {
                return HeadOutcome::Reject(Status::BadRequest, "Malformed request.");
            }
            HeadParse::Partial => {}
        }
        if filled == buffer.len() {
            return HeadOutcome::Reject(Status::HeadTooLarge, "Request head too large.");
        }
        let Some(remaining) = time_left(started, shared.config.head_deadline) else {
            return HeadOutcome::Close;
        };
        if shared.is_stopping() {
            return HeadOutcome::Close;
        }
        // A short receive timeout per call keeps the wall-clock deadline and the stop flag
        // in charge even when the peer sends one byte at a time.
        if stream.set_read_timeout(Some(remaining.min(IO_POLL_SLICE))).is_err() {
            return HeadOutcome::Close;
        }
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return HeadOutcome::Close,
            Ok(count) => filled += count,
            Err(error) if is_retryable(&error) => {}
            Err(_) => return HeadOutcome::Close,
        }
    }
}

/// Returns the time left before a deadline.
///
/// # Inputs
///
/// * `started` — when the timed operation began.
/// * `allowed` — how long it may take in total.
///
/// # Returns
///
/// The remaining time, or `None` once the deadline has passed.
fn time_left(started: Instant, allowed: Duration) -> Option<Duration> {
    allowed
        .checked_sub(started.elapsed())
        .filter(|remaining| !remaining.is_zero())
}

/// Tells a socket call that merely timed out or was interrupted from a real failure.
///
/// # Inputs
///
/// * `error` — the error a socket read or write returned.
///
/// # Returns
///
/// `true` when the call should simply be repeated after re-checking the deadline.
fn is_retryable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

/// Decides the response to a parsed request, following the plan's request flow in order.
///
/// # Inputs
///
/// * `head` — the parsed request head.
/// * `shared` — the server state.
///
/// # Returns
///
/// The response: 405, 400, 403, 503, 404, 301, a listing, or a file.
fn build_response(head: &RequestHead, shared: &Shared) -> Response {
    // First check of every request: nothing but GET and HEAD goes any further.
    if head.method == Method::Other {
        return method_not_allowed_response();
    }
    let host = match &head.host {
        HostHeader::Value(host) => host,
        HostHeader::Missing | HostHeader::Invalid => {
            return error_response(Status::BadRequest, "Exactly one Host header is required.");
        }
    };
    // is_host_allowed(host, hostname): true for IP literals, localhost, and this machine's
    // own name (bare or .local); anything else may be a DNS-rebinding page.
    if !is_host_allowed(host, &shared.hostname) {
        return error_response(Status::Forbidden, "Host name not accepted; use the IP address.");
    }
    if !head.raw_path.starts_with(b"/") {
        return error_response(Status::BadRequest, "The request path must start with a slash.");
    }
    let entry = match open_requested_entry(&head.raw_path, shared) {
        Ok(entry) => entry,
        Err(response) => return response,
    };
    // percent_decode(bytes): the path with every `%XX` replaced by its byte. The walk has
    // already accepted the path, so every escape is complete.
    let decoded_path: Vec<u8> = percent_encoding::percent_decode(&head.raw_path).collect();
    match entry.kind {
        EntryKind::Directory => directory_response(&entry, &decoded_path, head.accepts_html),
        EntryKind::RegularFile => file_response(entry),
        EntryKind::Other => error_response(Status::Forbidden, "Not a regular file or directory."),
    }
}

/// Opens the entry a request path names, re-opening the root for this request.
///
/// # Inputs
///
/// * `raw_path` — the request path as received, without the query string.
/// * `shared` — the server state (root path and storage check).
///
/// # Returns
///
/// The opened entry, or the error response to send: 503 when the storage check fails or the
/// root cannot be opened, otherwise the status the walk's rejection maps to.
fn open_requested_entry(raw_path: &[u8], shared: &Shared) -> Result<OpenedEntry, Response> {
    let storage_gone =
        || error_response(Status::ServiceUnavailable, "Backup storage is not available.");
    if !(shared.storage_available)() {
        return Err(storage_gone());
    }
    // open_root(path): directory descriptor of the share root, or the OS error.
    let root = open_root(&shared.root).map_err(|_| storage_gone())?;
    // open_beneath(root, raw_path): decodes the path and walks it with openat(O_NOFOLLOW);
    // returns the final descriptor with its fstat, or a typed rejection.
    open_beneath(root.as_fd(), raw_path).map_err(rejection_response)
}

/// Maps a rejection of the descriptor walk onto its error response.
///
/// # Inputs
///
/// * `rejection` — why the path was not opened.
///
/// # Returns
///
/// A 400, 404, or 403 response.
fn rejection_response(rejection: OpenRejection) -> Response {
    match rejection {
        OpenRejection::BadRequest => error_response(Status::BadRequest, "Malformed path."),
        OpenRejection::NotFound => error_response(Status::NotFound, "Not found."),
        OpenRejection::Forbidden => error_response(
            Status::Forbidden,
            "Not served: a symbolic link, or not readable by the share.",
        ),
    }
}

/// Builds the response for an opened directory: a redirect or a listing.
///
/// # Inputs
///
/// * `entry` — the opened directory.
/// * `decoded_path` — the decoded request path.
/// * `accepts_html` — whether the client asked for HTML.
///
/// # Returns
///
/// 301 to the slashed path when the request path lacks its trailing slash; otherwise the
/// listing as HTML or JSON, or 500 when the directory cannot be read.
fn directory_response(entry: &OpenedEntry, decoded_path: &[u8], accepts_html: bool) -> Response {
    // The walk ignores a trailing slash, so the raw path is checked here: relative links in
    // a listing only resolve correctly when the directory URL ends with one.
    if !decoded_path.ends_with(b"/") {
        return redirect_response(decoded_path);
    }
    // read_listing(fd, path): one level of the directory behind `fd`, sorted, never followed.
    let entries = match read_listing(entry.fd.as_fd(), decoded_path) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!("read share: could not read a directory: {error}");
            return error_response(Status::InternalError, "The directory could not be read.");
        }
    };
    if accepts_html {
        // render_html(path, entries): the escaped HTML index page as bytes.
        return bytes_response(
            "text/html; charset=utf-8",
            render_html(decoded_path, &entries),
        );
    }
    // render_json(path, entries): the JSON listing document as bytes.
    match render_json(decoded_path, &entries) {
        Ok(json) => bytes_response("application/json", json),
        Err(error) => {
            tracing::warn!("read share: could not serialize a listing: {error}");
            error_response(Status::InternalError, "The listing could not be produced.")
        }
    }
}

/// Builds the 301 that adds the trailing slash to a directory path.
///
/// # Inputs
///
/// * `decoded_path` — the decoded request path of the directory, without trailing slash.
///
/// # Returns
///
/// A 301 whose `Location` is the path percent-encoded again plus `/`. Re-encoding the
/// decoded bytes means the header value contains only URL-safe ASCII, never a control byte.
fn redirect_response(decoded_path: &[u8]) -> Response {
    // percent_encode_path(bytes): `%XX`-encodes everything except letters, digits, -._~ and /.
    let location = format!("{}/", percent_encode_path(decoded_path));
    let mut response = error_response(Status::MovedPermanently, "Directory paths end with a slash.");
    response.head.extra_headers.push(("Location", location));
    response
}

/// Builds the response that sends a regular file.
///
/// # Inputs
///
/// * `entry` — the opened regular file with its `fstat` size.
///
/// # Returns
///
/// A 200 announcing exactly the stat'd size, as an opaque download: `octet-stream` plus a
/// bare `attachment` disposition, so a backed-up HTML file never renders in a browser and
/// no file name ever enters a header.
fn file_response(entry: OpenedEntry) -> Response {
    Response {
        head: ResponseHead {
            status: Status::Ok,
            content_type: "application/octet-stream",
            content_length: entry.size,
            extra_headers: vec![("Content-Disposition", "attachment".to_string())],
        },
        body: Body::File {
            // File::from(fd): wraps the descriptor the walk returned; no second open by path.
            file: File::from(entry.fd),
            length: entry.size,
        },
    }
}

/// Builds a 200 response with an in-memory body.
///
/// # Inputs
///
/// * `content_type` — value of `Content-Type`.
/// * `body` — the complete body.
///
/// # Returns
///
/// The response, with `Content-Length` set to the body's length.
fn bytes_response(content_type: &'static str, body: Vec<u8>) -> Response {
    Response {
        head: ResponseHead {
            status: Status::Ok,
            content_type,
            content_length: body.len() as u64,
            extra_headers: Vec::new(),
        },
        body: Body::Bytes(body),
    }
}

/// Builds a response whose body is one line of plain text.
///
/// # Inputs
///
/// * `status` — the response status.
/// * `message` — one line saying what happened (a constant, never request data).
///
/// # Returns
///
/// The response with the message plus a newline as its body.
fn error_response(status: Status, message: &'static str) -> Response {
    let body = format!("{message}\n").into_bytes();
    Response {
        head: ResponseHead {
            status,
            content_type: TEXT_PLAIN,
            content_length: body.len() as u64,
            extra_headers: Vec::new(),
        },
        body: Body::Bytes(body),
    }
}

/// Builds the 405 sent for every method other than `GET` and `HEAD`.
///
/// # Returns
///
/// A 405 with `Allow: GET, HEAD`.
fn method_not_allowed_response() -> Response {
    let mut response =
        error_response(Status::MethodNotAllowed, "Read-only share: only GET and HEAD are allowed.");
    response.head.extra_headers.push(("Allow", "GET, HEAD".to_string()));
    response
}

/// Sends a response: the head, then the body unless it is suppressed.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `response` — the response to send.
/// * `include_body` — `false` for `HEAD` requests.
/// * `shared` — the server state (chunk size, chunk deadline, stop flag).
///
/// # Returns
///
/// `Ok(())` when everything was written; `Err` when the transfer ended early.
fn send_response(
    stream: &mut TcpStream,
    response: Response,
    include_body: bool,
    shared: &Shared,
) -> std::io::Result<()> {
    // render_response_head(head): status line, the fixed hardening headers, and the extras.
    write_chunk(stream, &render_response_head(&response.head), shared)?;
    if !include_body {
        return Ok(());
    }
    match response.body {
        Body::Bytes(bytes) => send_bytes(stream, &bytes, shared),
        Body::File { file, length } => send_file(stream, file, length, shared),
    }
}

/// Sends an in-memory body in chunks, each under the chunk deadline.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `bytes` — the body.
/// * `shared` — the server state.
///
/// # Returns
///
/// `Ok(())` when the whole body was written; `Err` when a chunk missed its deadline, stop
/// was requested, or the peer went away.
fn send_bytes(stream: &mut TcpStream, bytes: &[u8], shared: &Shared) -> std::io::Result<()> {
    for chunk in bytes.chunks(shared.config.chunk_size.max(1)) {
        write_chunk(stream, chunk, shared)?;
    }
    Ok(())
}

/// Streams exactly `length` bytes of a file, or ends the connection short.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `file` — the opened regular file, positioned at its start.
/// * `length` — the announced `Content-Length`.
/// * `shared` — the server state.
///
/// # Returns
///
/// `Ok(())` after exactly `length` bytes; `Err(UnexpectedEof)` when the file turned out
/// shorter (it shrank after it was opened), in which case nothing is padded and the caller
/// closes the connection, which the client sees as a short body. A file that grew is cut
/// off at `length`.
fn send_file(
    stream: &mut TcpStream,
    mut file: File,
    length: u64,
    shared: &Shared,
) -> std::io::Result<()> {
    let mut buffer = vec![0u8; shared.config.chunk_size.max(1)];
    let mut remaining = length;
    while remaining > 0 {
        // Never read past the announced length, even if the file has grown since the fstat.
        let wanted = usize::try_from(remaining).map_or(buffer.len(), |left| left.min(buffer.len()));
        let filled = read_some(&mut file, &mut buffer[..wanted])?;
        if filled == 0 {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "file is shorter than its announced length",
            ));
        }
        write_chunk(stream, &buffer[..filled], shared)?;
        remaining -= filled as u64;
    }
    Ok(())
}

/// Reads once from a file, retrying only when interrupted by a signal.
///
/// # Inputs
///
/// * `file` — the file to read from.
/// * `buffer` — where to put the bytes.
///
/// # Returns
///
/// The number of bytes read (0 at end of file), or the read error.
fn read_some(file: &mut File, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match file.read(buffer) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Writes one chunk under the server's chunk deadline.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `bytes` — the chunk (at most one chunk size).
/// * `shared` — the server state.
///
/// # Returns
///
/// See [`write_with_deadline`].
fn write_chunk(stream: &mut TcpStream, bytes: &[u8], shared: &Shared) -> std::io::Result<()> {
    write_with_deadline(stream, bytes, shared.config.chunk_deadline, &shared.stop)
}

/// Writes all of `bytes` within a wall-clock deadline, watching the stop flag.
///
/// The deadline covers the whole chunk across partial writes: the socket is given only a
/// short send timeout per call, and elapsed time is checked between calls. A peer that
/// accepts a few bytes now and then therefore runs out of time exactly like one that
/// accepts nothing, which a plain socket send timeout would not catch.
///
/// # Inputs
///
/// * `stream` — the connection.
/// * `bytes` — the bytes to write.
/// * `deadline` — wall-clock time allowed for all of them.
/// * `stop` — the server's stop flag.
///
/// # Returns
///
/// `Ok(())` when every byte was handed to the kernel; `Err(TimedOut)` when the deadline
/// passed first; another `Err` when stop was requested or the peer went away.
fn write_with_deadline(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    deadline: Duration,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let started = Instant::now();
    while !bytes.is_empty() {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("the read share is stopping"));
        }
        let Some(remaining) = time_left(started, deadline) else {
            return Err(std::io::Error::new(ErrorKind::TimedOut, "chunk deadline missed"));
        };
        // set_write_timeout(Some(d)): a blocked send gives up after `d` with WouldBlock or
        // TimedOut (possibly after a partial write, which is returned as Ok(n) instead).
        stream.set_write_timeout(Some(remaining.min(IO_POLL_SLICE)))?;
        match stream.write(bytes) {
            Ok(0) => return Err(std::io::Error::new(ErrorKind::WriteZero, "peer accepts no data")),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if is_retryable(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_share::http::server_header_value;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicU32;

    /// Counter that keeps temp directory names unique within one test process.
    static TEMP_DIR_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Size of the sparse file used to stall transfers: far more than the kernel buffers of
    /// a loopback connection hold, so a server writing it to an idle reader must block.
    const HUGE_FILE_BYTES: u64 = 256 * 1024 * 1024;

    /// Header names of a file response, in the order the server writes them.
    const FILE_HEADER_NAMES: [&str; 6] = [
        "Server",
        "X-Content-Type-Options",
        "Connection",
        "Content-Type",
        "Content-Length",
        "Content-Disposition",
    ];

    /// A server over its own temp root; stopping and cleanup happen on drop.
    struct TestShare {
        /// The share root (a fresh temp directory).
        root: PathBuf,
        /// The running server.
        server: ReadShareServerHandle,
    }

    impl TestShare {
        /// Returns the server's port.
        fn port(&self) -> u16 {
            self.server.port()
        }
    }

    impl Drop for TestShare {
        /// Stops the server and removes the temp root.
        fn drop(&mut self) {
            self.server.stop();
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    /// A parsed HTTP response as the raw test client saw it.
    #[derive(Debug)]
    struct Reply {
        /// Status code from the status line.
        status: u16,
        /// Header names and values in wire order.
        headers: Vec<(String, String)>,
        /// Everything after the blank line, until the connection closed.
        body: Vec<u8>,
    }

    impl Reply {
        /// Returns the value of the single header called `name` (case-insensitive).
        ///
        /// # Returns
        ///
        /// The value, or `None` when absent; panics when the header occurs more than once.
        fn header(&self, name: &str) -> Option<&str> {
            let mut values = self
                .headers
                .iter()
                .filter(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str());
            let first = values.next();
            assert!(values.next().is_none(), "header {name} occurs more than once");
            first
        }

        /// Returns the header names in wire order.
        fn header_names(&self) -> Vec<&str> {
            self.headers.iter().map(|(name, _)| name.as_str()).collect()
        }

        /// Returns the body as text.
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }

        /// Parses the body as JSON.
        fn json(&self) -> serde_json::Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    /// Creates a fresh, empty temp directory for one test.
    ///
    /// # Inputs
    ///
    /// * `label` — short test name included in the directory name.
    ///
    /// # Returns
    ///
    /// Path of the created directory.
    fn make_temp_dir(label: &str) -> PathBuf {
        let unique = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "backr-share-server-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Returns limits suited to tests: production caps and sizes, generous deadlines that
    /// individual tests shrink, and a fast accept poll.
    fn test_config() -> ReadShareServerConfig {
        ReadShareServerConfig {
            chunk_deadline: Duration::from_secs(10),
            head_deadline: Duration::from_secs(5),
            accept_poll_interval: Duration::from_millis(5),
            ..ReadShareServerConfig::default()
        }
    }

    /// Returns a storage check that always reports the storage as available.
    fn storage_always_available() -> StorageCheck {
        Arc::new(|| true)
    }

    /// Starts a server on an ephemeral port over a fresh temp root.
    ///
    /// # Inputs
    ///
    /// * `label` — short test name for the temp directory.
    /// * `config` — limits to run with.
    ///
    /// # Returns
    ///
    /// The running share.
    fn start_share(label: &str, config: ReadShareServerConfig) -> TestShare {
        let root = make_temp_dir(label);
        let server =
            start_read_share_server(&root, 0, storage_always_available(), config).unwrap();
        TestShare { root, server }
    }

    /// Opens a client connection to a local server.
    ///
    /// # Inputs
    ///
    /// * `port` — the server's port.
    ///
    /// # Returns
    ///
    /// The connected stream, with a read timeout so a broken server fails a test instead of
    /// hanging it.
    fn connect(port: u16) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream
    }

    /// Reads from a connection until the server closes it (or resets it, or the test's
    /// safety timeout fires).
    ///
    /// # Inputs
    ///
    /// * `stream` — the client connection.
    ///
    /// # Returns
    ///
    /// Every byte received.
    fn read_until_closed(stream: &mut TcpStream) -> Vec<u8> {
        let mut received = Vec::new();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return received,
                Ok(count) => received.extend_from_slice(&buffer[..count]),
            }
        }
    }

    /// Reads a response head byte by byte, leaving the body unread.
    ///
    /// # Inputs
    ///
    /// * `stream` — the client connection.
    ///
    /// # Returns
    ///
    /// The head including its terminating blank line.
    fn read_head_only(stream: &mut TcpStream) -> Vec<u8> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let count = stream.read(&mut byte).unwrap();
            assert_eq!(count, 1, "connection closed inside the response head");
            head.push(byte[0]);
        }
        head
    }

    /// Splits raw response bytes into status, headers, and body.
    ///
    /// # Inputs
    ///
    /// * `raw` — everything the server sent.
    ///
    /// # Returns
    ///
    /// The parsed reply; panics when the bytes are not a well-formed response head.
    fn parse_reply(raw: &[u8]) -> Reply {
        let head_end = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("response has no head terminator");
        let head = std::str::from_utf8(&raw[..head_end]).expect("response head is not UTF-8");
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap();
        assert!(status_line.starts_with("HTTP/1.1 "), "bad status line {status_line:?}");
        let status = status_line[9..12].parse().unwrap();
        let headers = lines
            .map(|line| {
                let (name, value) = line.split_once(": ").expect("malformed header line");
                assert!(!line.contains(['\r', '\n']), "raw line break inside a header");
                (name.to_string(), value.to_string())
            })
            .collect();
        Reply {
            status,
            headers,
            body: raw[head_end + 4..].to_vec(),
        }
    }

    /// Sends raw request bytes and returns the parsed response.
    ///
    /// # Inputs
    ///
    /// * `port` — the server's port.
    /// * `request` — the exact bytes to send.
    ///
    /// # Returns
    ///
    /// The reply. A failed write is tolerated: the server may answer and close before it
    /// has been sent everything.
    fn send_raw(port: u16, request: &[u8]) -> Reply {
        let mut stream = connect(port);
        // The server may legitimately close before reading all of an oversized request.
        let _ = stream.write_all(request);
        parse_reply(&read_until_closed(&mut stream))
    }

    /// Sends a request with a valid `Host` header plus optional extra header lines.
    ///
    /// # Inputs
    ///
    /// * `port` — the server's port.
    /// * `method` — request method.
    /// * `target` — request target, already percent-encoded.
    /// * `extra_headers` — complete header lines, each ending with CR LF (may be empty).
    ///
    /// # Returns
    ///
    /// The reply.
    fn fetch_with(port: u16, method: &str, target: &str, extra_headers: &str) -> Reply {
        let request =
            format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra_headers}\r\n");
        send_raw(port, request.as_bytes())
    }

    /// Sends a `GET` with a valid `Host` header.
    fn get(port: u16, target: &str) -> Reply {
        fetch_with(port, "GET", target, "")
    }

    /// Sends a `GET` that asks for HTML, as a browser does.
    fn get_html(port: u16, target: &str) -> Reply {
        fetch_with(port, "GET", target, "Accept: text/html,application/xhtml+xml\r\n")
    }

    /// Finds the entry called `name` in a JSON listing.
    ///
    /// # Inputs
    ///
    /// * `listing` — a parsed JSON listing document.
    /// * `name` — the entry's display name.
    ///
    /// # Returns
    ///
    /// The entry object; panics when it is not listed.
    fn entry_named<'a>(listing: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
        listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("no entry named {name:?} in {listing}"))
    }

    /// Creates a sparse file of [`HUGE_FILE_BYTES`] (no disk space is used).
    ///
    /// # Inputs
    ///
    /// * `path` — where to create it.
    fn create_huge_sparse_file(path: &Path) {
        File::create(path).unwrap().set_len(HUGE_FILE_BYTES).unwrap();
    }

    /// Requests a file and reads only the response head, leaving the transfer stalled.
    ///
    /// # Inputs
    ///
    /// * `port` — the server's port.
    /// * `target` — request target of a large file.
    ///
    /// # Returns
    ///
    /// The open connection, with nothing of the body read.
    fn start_stalled_download(port: u16, target: &str) -> TcpStream {
        let mut stream = connect(port);
        let request = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let head = parse_reply(&read_head_only(&mut stream));
        assert_eq!(head.status, 200);
        assert_eq!(head.header("Content-Length"), Some(HUGE_FILE_BYTES.to_string().as_str()));
        stream
    }

    /// Waits until a condition holds.
    ///
    /// # Inputs
    ///
    /// * `limit` — longest time to wait.
    /// * `condition` — polled every few milliseconds.
    ///
    /// # Returns
    ///
    /// `true` when the condition held within the limit.
    fn wait_until(limit: Duration, condition: impl Fn() -> bool) -> bool {
        let started = Instant::now();
        while started.elapsed() < limit {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    /// Creates a FIFO.
    ///
    /// # Inputs
    ///
    /// * `path` — where to create it.
    #[cfg(target_os = "linux")]
    fn make_fifo(path: &Path) {
        // rustix::fs::mknodat(dirfd, path, type, mode, dev): mknod(2); creates the FIFO.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o644),
            0,
        )
        .unwrap();
    }

    /// The peer rule passes private, link-local, and loopback IPv4 and nothing else.
    #[test]
    fn peer_rule_allows_only_local_ipv4() {
        for allowed in ["192.168.1.5", "10.0.0.1", "172.16.0.1", "172.31.255.254", "169.254.1.1", "127.0.0.1"] {
            assert!(is_peer_allowed(allowed.parse().unwrap()), "{allowed} should pass");
        }
        for refused in ["8.8.8.8", "100.64.0.1", "172.32.0.1", "192.169.0.1", "0.0.0.0", "::1", "fe80::1", "fd00::1"] {
            assert!(!is_peer_allowed(refused.parse().unwrap()), "{refused} should fail");
        }
    }

    /// The default limits are the documented production values.
    #[test]
    fn default_config_matches_the_documented_limits() {
        let config = ReadShareServerConfig::default();
        assert_eq!(config.max_connections, 16);
        assert_eq!(config.max_connections_per_peer, 4);
        assert_eq!(config.chunk_deadline, Duration::from_secs(15));
        assert_eq!(config.head_deadline, Duration::from_secs(5));
        assert_eq!(config.max_head_bytes, 8 * 1024);
        assert_eq!(config.chunk_size, 64 * 1024);
    }

    /// `GET /` returns a JSON listing of the project directories, each with an href.
    #[test]
    fn root_lists_projects_as_json() {
        let share = start_share("root-json", test_config());
        std::fs::create_dir(share.root.join("Backr")).unwrap();
        std::fs::create_dir(share.root.join("helium")).unwrap();

        let reply = get(share.port(), "/");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("Content-Type"), Some("application/json"));
        let listing = reply.json();
        assert_eq!(listing["path"], "/");
        assert_eq!(listing["entries"].as_array().unwrap().len(), 2);
        assert_eq!(entry_named(&listing, "Backr")["href"], "/Backr/");
        assert_eq!(entry_named(&listing, "Backr")["kind"], "dir");
        assert_eq!(entry_named(&listing, "helium")["href"], "/helium/");
    }

    /// `GET /` with `Accept: text/html` returns an HTML index with a link per project.
    #[test]
    fn root_lists_projects_as_html_for_browsers() {
        let share = start_share("root-html", test_config());
        std::fs::create_dir(share.root.join("Backr")).unwrap();
        std::fs::create_dir(share.root.join("helium")).unwrap();

        let reply = get_html(share.port(), "/");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("Content-Type"), Some("text/html; charset=utf-8"));
        let page = reply.text();
        assert!(page.contains("<a href=\"/Backr/\">Backr/</a>"));
        assert!(page.contains("<a href=\"/helium/\">helium/</a>"));
        assert!(!page.contains("Parent directory"), "the root has no parent link");
    }

    /// `GET` on a file returns its exact bytes with the download headers; `HEAD` returns
    /// the same head and no body.
    #[test]
    fn file_is_served_exactly_and_head_matches_get() {
        let share = start_share("file", test_config());
        let snapshot = share.root.join("Backr").join("2026-11-28_14-37-34");
        std::fs::create_dir_all(&snapshot).unwrap();
        // Larger than three chunks, with a pattern that would expose reordering or padding.
        let content: Vec<u8> = (0..200_000u32).map(|index| (index % 251) as u8).collect();
        std::fs::write(snapshot.join("data.bin"), &content).unwrap();

        let target = "/Backr/2026-11-28_14-37-34/data.bin";
        let got = get(share.port(), target);
        assert_eq!(got.status, 200);
        assert_eq!(got.body, content);
        assert_eq!(got.header("Content-Length"), Some("200000"));
        assert_eq!(got.header("Content-Type"), Some("application/octet-stream"));
        assert_eq!(got.header("Content-Disposition"), Some("attachment"));
        assert_eq!(got.header_names(), FILE_HEADER_NAMES);

        let head = fetch_with(share.port(), "HEAD", target, "");
        assert_eq!(head.status, 200);
        assert_eq!(head.headers, got.headers);
        assert!(head.body.is_empty());
    }

    /// An empty file is served as a 200 with no body.
    #[test]
    fn empty_file_is_served() {
        let share = start_share("empty-file", test_config());
        std::fs::write(share.root.join("empty"), b"").unwrap();
        let reply = get(share.port(), "/empty");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.header("Content-Length"), Some("0"));
        assert!(reply.body.is_empty());
    }

    /// `HEAD` on a directory returns the listing's head with no body.
    #[test]
    fn head_on_a_directory_has_no_body() {
        let share = start_share("head-dir", test_config());
        std::fs::create_dir(share.root.join("Backr")).unwrap();
        let got = get(share.port(), "/");
        let head = fetch_with(share.port(), "HEAD", "/", "");
        assert_eq!(head.status, 200);
        assert_eq!(head.headers, got.headers);
        assert!(head.body.is_empty());
    }

    /// Every write method gets 405 with `Allow`, and the file is untouched.
    #[test]
    fn write_methods_get_405_and_change_nothing() {
        let share = start_share("methods", test_config());
        let path = share.root.join("keep.txt");
        std::fs::write(&path, b"original").unwrap();
        let modified_before = std::fs::metadata(&path).unwrap().modified().unwrap();

        for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS", "MKCOL"] {
            let reply = fetch_with(share.port(), method, "/keep.txt", "Content-Length: 3\r\n\r\nnew");
            assert_eq!(reply.status, 405, "{method}");
            assert_eq!(reply.header("Allow"), Some("GET, HEAD"), "{method}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), modified_before);
        let names: Vec<_> = std::fs::read_dir(&share.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("keep.txt")]);
    }

    /// A `POST` announcing a large body is answered with 405 without the body being read:
    /// the reply arrives although the body is never sent.
    #[test]
    fn post_is_refused_without_reading_the_body() {
        let share = start_share("post-body", test_config());
        let port = share.port();
        let mut stream = connect(port);
        let head = format!(
            "POST /upload HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 8388608\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();

        let started = Instant::now();
        let reply = parse_reply(&read_until_closed(&mut stream));
        assert_eq!(reply.status, 405);
        assert_eq!(reply.header("Allow"), Some("GET, HEAD"));
        // Well under the 5 s head deadline: the server did not wait for any body byte.
        assert!(started.elapsed() < Duration::from_secs(2));

        // A client that does push a large body still gets the 405.
        let mut request = head.into_bytes();
        request.extend(std::iter::repeat_n(b'x', 1024 * 1024));
        assert_eq!(send_raw(port, &request).status, 405);
    }

    /// A missing path is a 404.
    #[test]
    fn missing_path_is_404() {
        let share = start_share("missing", test_config());
        std::fs::create_dir(share.root.join("Backr")).unwrap();
        assert_eq!(get(share.port(), "/nope").status, 404);
        assert_eq!(get(share.port(), "/Backr/nope/deeper").status, 404);
        assert_eq!(fetch_with(share.port(), "HEAD", "/nope", "").status, 404);
    }

    /// A directory without its trailing slash redirects to the slashed path.
    #[test]
    fn directory_without_slash_redirects() {
        let share = start_share("redirect", test_config());
        std::fs::create_dir_all(share.root.join("Backr").join("Submissions (Copy)")).unwrap();

        let reply = get(share.port(), "/Backr");
        assert_eq!(reply.status, 301);
        assert_eq!(reply.header("Location"), Some("/Backr/"));

        let reply = get(share.port(), "/Backr/Submissions%20(Copy)?download=1");
        assert_eq!(reply.status, 301);
        assert_eq!(reply.header("Location"), Some("/Backr/Submissions%20%28Copy%29/"));
        assert_eq!(get(share.port(), "/Backr/Submissions%20%28Copy%29/").status, 200);
    }

    /// The query string is ignored.
    #[test]
    fn query_string_is_ignored() {
        let share = start_share("query", test_config());
        std::fs::create_dir(share.root.join("dir")).unwrap();
        std::fs::write(share.root.join("dir").join("a.txt"), b"abc").unwrap();

        let listing = get(share.port(), "/dir/?x=1");
        assert_eq!(listing.status, 200);
        assert_eq!(entry_named(&listing.json(), "a.txt")["href"], "/dir/a.txt");
        assert_eq!(get(share.port(), "/dir/a.txt?x=../../etc/passwd").body, b"abc");
    }

    /// Nothing is served through a symlink, and symlinks are listed as such.
    #[test]
    fn symlinks_are_listed_but_never_served() {
        let share = start_share("symlink", test_config());
        let outside = make_temp_dir("symlink-outside");
        std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
        std::fs::write(share.root.join("real.txt"), b"data").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), share.root.join("out-link")).unwrap();
        std::os::unix::fs::symlink("real.txt", share.root.join("in-link")).unwrap();
        std::os::unix::fs::symlink(&outside, share.root.join("dir-link")).unwrap();

        for target in ["/out-link", "/in-link", "/dir-link", "/dir-link/", "/dir-link/secret.txt"] {
            let reply = get(share.port(), target);
            assert_eq!(reply.status, 403, "{target}");
            assert!(!reply.text().contains("SECRET"), "{target}");
        }
        let listing = get(share.port(), "/").json();
        for name in ["out-link", "in-link", "dir-link"] {
            assert_eq!(entry_named(&listing, name)["kind"], "symlink", "{name}");
        }
        assert_eq!(entry_named(&listing, "real.txt")["kind"], "file");
        std::fs::remove_dir_all(&outside).ok();
    }

    /// A FIFO is refused at once and listed as kind `other`.
    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_is_refused_promptly_and_listed_as_other() {
        let share = start_share("fifo", test_config());
        make_fifo(&share.root.join("pipe"));

        let started = Instant::now();
        let reply = get(share.port(), "/pipe");
        assert_eq!(reply.status, 403);
        assert!(started.elapsed() < Duration::from_secs(2), "a FIFO must not block the server");
        assert_eq!(entry_named(&get(share.port(), "/").json(), "pipe")["kind"], "other");
    }

    /// A file the server's user cannot read is a 403.
    #[test]
    fn unreadable_file_is_403() {
        let share = start_share("mode000", test_config());
        let path = share.root.join("locked");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores file modes, so the scenario cannot be set up when running as root.
        if File::open(&path).is_err() {
            assert_eq!(get(share.port(), "/locked").status, 403);
        }
    }

    /// Only IP literals, localhost, and this machine's own names are accepted as `Host`.
    #[test]
    fn host_header_allow_list_is_enforced() {
        let share = start_share("host", test_config());
        let port = share.port();
        let with_host = |host_line: &str| {
            send_raw(port, format!("GET / HTTP/1.1\r\n{host_line}\r\n").as_bytes()).status
        };
        let hostname = hostname_short();

        assert_eq!(with_host("Host: evil.example\r\n"), 403);
        assert_eq!(with_host(&format!("Host: evil.example:{port}\r\n")), 403);
        assert_eq!(with_host(&format!("Host: {hostname}.evil.example\r\n")), 403);
        assert_eq!(with_host(&format!("Host: 127.0.0.1:{port}\r\n")), 200);
        assert_eq!(with_host("Host: 192.168.1.42\r\n"), 200);
        assert_eq!(with_host(&format!("Host: localhost:{port}\r\n")), 200);
        assert_eq!(with_host(&format!("Host: {hostname}\r\n")), 200);
        assert_eq!(with_host(&format!("Host: {}.LOCAL:{port}\r\n", hostname.to_uppercase())), 200);
        assert_eq!(with_host(""), 400, "a missing Host header is a bad request");
        assert_eq!(with_host("Host: 127.0.0.1\r\nHost: evil.example\r\n"), 400);
    }

    /// Every kind of response carries the hardening headers, exactly one `Server` header,
    /// a truthful `Content-Length`, and never a CORS header.
    #[test]
    fn every_response_has_the_fixed_headers_and_no_cors() {
        let share = start_share("headers", test_config());
        let port = share.port();
        std::fs::create_dir(share.root.join("dir")).unwrap();
        std::fs::write(share.root.join("file.txt"), b"content").unwrap();
        std::os::unix::fs::symlink("file.txt", share.root.join("link")).unwrap();

        let origin = "Origin: http://evil.example\r\n";
        let replies = [
            (200, fetch_with(port, "GET", "/", origin)),
            (200, fetch_with(port, "GET", "/", &format!("{origin}Accept: text/html\r\n"))),
            (200, fetch_with(port, "GET", "/file.txt", origin)),
            (301, fetch_with(port, "GET", "/dir", origin)),
            (400, fetch_with(port, "GET", "/a/../b", origin)),
            (403, fetch_with(port, "GET", "/link", origin)),
            (404, fetch_with(port, "GET", "/missing", origin)),
            (405, fetch_with(port, "OPTIONS", "/", &format!("{origin}Access-Control-Request-Method: GET\r\n"))),
            (403, send_raw(port, format!("GET / HTTP/1.1\r\nHost: evil.example\r\n{origin}\r\n").as_bytes())),
            (400, send_raw(port, b"not an http request\r\n\r\n")),
        ];
        for (expected_status, reply) in &replies {
            assert_eq!(reply.status, *expected_status);
            assert_eq!(reply.header("Server"), Some(server_header_value().as_str()));
            assert_eq!(reply.header("X-Content-Type-Options"), Some("nosniff"));
            assert_eq!(reply.header("Connection"), Some("close"));
            assert_eq!(reply.header("Content-Length"), Some(reply.body.len().to_string().as_str()));
            for name in reply.header_names() {
                assert!(
                    !name.to_ascii_lowercase().starts_with("access-control"),
                    "status {expected_status} sent {name}"
                );
            }
            if *expected_status >= 300 {
                assert_eq!(reply.header("Content-Type"), Some(TEXT_PLAIN));
                assert_eq!(reply.text().lines().count(), 1, "error bodies are one line");
            }
        }
        assert_eq!(
            server_header_value(),
            format!("backr-read-share/{}", crate::version())
        );
    }

    /// Malformed paths are bad requests.
    #[test]
    fn malformed_paths_are_400() {
        let share = start_share("badpath", test_config());
        std::fs::create_dir_all(share.root.join("a").join("b")).unwrap();
        for target in ["/a/../a/", "/%2e%2e/", "/a//b/", "/a/%00", "/a/%zz", "//a/", "a/b/", "*", "http://127.0.0.1/a/"] {
            assert_eq!(get(share.port(), target).status, 400, "{target}");
        }
    }

    /// A name that is markup appears escaped in the HTML index.
    #[test]
    fn html_listing_escapes_names() {
        let share = start_share("escape", test_config());
        std::fs::create_dir(share.root.join("<script>")).unwrap();
        let page = get_html(share.port(), "/").text();
        assert!(!page.contains("<script>"));
        assert!(page.contains("<a href=\"/%3Cscript%3E/\">&lt;script&gt;/</a>"));
    }

    /// Hostile names get root-absolute, fully encoded hrefs, and fetching each href returns
    /// a well-formed response with no extra header.
    #[test]
    fn hostile_names_cannot_inject_schemes_or_headers() {
        let share = start_share("hostile", test_config());
        let names: [&[u8]; 4] = [
            b"javascript:alert(1)",
            b"a\"b",
            b"x\r\nSet-Cookie: pwned=1",
            b"caf\xe9 \xff",
        ];
        for name in names {
            std::fs::write(share.root.join(OsStr::from_bytes(name)), name).unwrap();
        }

        let listing = get(share.port(), "/").json();
        let entries = listing["entries"].as_array().unwrap();
        assert_eq!(entries.len(), names.len());
        let mut bodies = Vec::new();
        for entry in entries {
            let href = entry["href"].as_str().unwrap();
            assert!(href.starts_with('/'), "{href}");
            assert!(
                href.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"/-._~%".contains(&byte)),
                "{href} has an unencoded byte"
            );
            let reply = get(share.port(), href);
            assert_eq!(reply.status, 200, "{href}");
            assert_eq!(reply.header_names(), FILE_HEADER_NAMES, "{href}");
            bodies.push(reply.body);
        }
        // Each file's content is its own raw name, so every href reached the right file.
        bodies.sort();
        let mut expected: Vec<Vec<u8>> = names.iter().map(|name| name.to_vec()).collect();
        expected.sort();
        assert_eq!(bodies, expected);

        // The HTML index of the same directory holds no live scheme link or raw quote.
        let page = get_html(share.port(), "/").text();
        assert!(!page.contains("href=\"javascript:"));
        assert!(page.contains("href=\"/javascript%3Aalert%281%29\""));
        assert!(page.contains("a&quot;b"));
    }

    /// The redirect for a directory whose name contains CR LF carries no raw control byte.
    #[test]
    fn redirect_location_cannot_carry_control_bytes() {
        let share = start_share("crlf-dir", test_config());
        std::fs::create_dir(share.root.join(OsStr::from_bytes(b"x\r\nX-Injected: 1"))).unwrap();

        let reply = get(share.port(), "/x%0D%0AX-Injected:%201");
        assert_eq!(reply.status, 301);
        let location = reply.header("Location").unwrap();
        assert_eq!(location, "/x%0D%0AX-Injected%3A%201/");
        assert!(location.bytes().all(|byte| !byte.is_ascii_control()));
        assert_eq!(
            reply.header_names(),
            ["Server", "X-Content-Type-Options", "Connection", "Content-Type", "Content-Length", "Location"]
        );
        assert_eq!(get(share.port(), location).status, 200);
    }

    /// A subdirectory's HTML index links to its parent, and only dirs and files are links.
    #[cfg(target_os = "linux")]
    #[test]
    fn html_subdirectory_links_parent_and_not_special_entries() {
        let share = start_share("html-sub", test_config());
        let snapshot = share.root.join("Backr").join("snap");
        std::fs::create_dir_all(snapshot.join("src")).unwrap();
        std::fs::write(snapshot.join("Cargo.toml"), vec![b'x'; 2048]).unwrap();
        std::os::unix::fs::symlink("Cargo.toml", snapshot.join("alias")).unwrap();
        make_fifo(&snapshot.join("pipe"));

        let page = get_html(share.port(), "/Backr/snap/").text();
        assert!(page.contains("<h1>/Backr/snap/</h1>"));
        assert!(page.contains("<a href=\"/Backr/\">Parent directory</a>"));
        assert!(page.contains("<a href=\"/Backr/snap/src/\">src/</a>"));
        assert!(page.contains("<a href=\"/Backr/snap/Cargo.toml\">Cargo.toml</a>"));
        assert!(page.contains("2.0 KiB"));
        assert!(page.contains(" UTC</td>"));
        assert!(!page.contains("href=\"/Backr/snap/alias"));
        assert!(!page.contains("href=\"/Backr/snap/pipe"));
        assert!(page.contains("alias (symlink, not served)"));
        assert!(page.contains("pipe (special file, not served)"));
        // Directories come first in both renderings.
        let listing = get(share.port(), "/Backr/snap/").json();
        assert_eq!(listing["entries"][0]["name"], "src");
    }

    /// A request head over the size limit is rejected.
    #[test]
    fn oversized_head_is_rejected() {
        let share = start_share("bighead", test_config());
        let port = share.port();
        let padding = "a".repeat(9000);
        let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {padding}\r\n\r\n");
        assert_eq!(send_raw(port, request.as_bytes()).status, 431);
        // A head just under the limit is still served.
        let padding = "a".repeat(7000);
        let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {padding}\r\n\r\n");
        assert_eq!(send_raw(port, request.as_bytes()).status, 200);
    }

    /// A connection that sends nothing, or never finishes its head, is closed without a
    /// reply once the head deadline passes.
    #[test]
    fn silent_and_unfinished_heads_are_closed_after_the_deadline() {
        let config = ReadShareServerConfig {
            head_deadline: Duration::from_millis(300),
            ..test_config()
        };
        let share = start_share("silent", config);

        let mut silent = connect(share.port());
        let mut unfinished = connect(share.port());
        unfinished.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n").unwrap();
        let started = Instant::now();
        assert!(read_until_closed(&mut silent).is_empty());
        assert!(read_until_closed(&mut unfinished).is_empty());
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(250), "closed too early: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "closed too late: {elapsed:?}");
        assert!(wait_until(Duration::from_secs(2), || share.server.active_connections() == 0));
    }

    /// A client that stops reading is dropped after the chunk deadline, and another client
    /// is served while it stalls.
    #[test]
    fn stalled_reader_is_dropped_and_does_not_block_others() {
        let config = ReadShareServerConfig {
            chunk_deadline: Duration::from_millis(300),
            ..test_config()
        };
        let share = start_share("stalled", config);
        create_huge_sparse_file(&share.root.join("huge.bin"));
        std::fs::write(share.root.join("small.txt"), b"still served").unwrap();

        let mut stalled = start_stalled_download(share.port(), "/huge.bin");
        assert_eq!(get(share.port(), "/small.txt").body, b"still served");

        let started = Instant::now();
        assert!(
            wait_until(Duration::from_secs(10), || share.server.active_connections() == 0),
            "the stalled transfer was never dropped"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        // Whatever the kernel had buffered is all the client ever gets: a short body.
        let received = read_until_closed(&mut stalled).len() as u64;
        assert!(received < HUGE_FILE_BYTES, "the whole file arrived");
    }

    /// A client that reads a few bytes at a time is dropped after the chunk deadline too.
    #[test]
    fn trickling_reader_is_dropped() {
        let config = ReadShareServerConfig {
            chunk_deadline: Duration::from_millis(300),
            ..test_config()
        };
        let share = start_share("trickle", config);
        create_huge_sparse_file(&share.root.join("huge.bin"));

        let mut trickling = start_stalled_download(share.port(), "/huge.bin");
        let started = Instant::now();
        let mut few_bytes = [0u8; 16];
        while share.server.active_connections() > 0 {
            assert!(started.elapsed() < Duration::from_secs(10), "the trickling reader was never dropped");
            let count = trickling.read(&mut few_bytes).unwrap();
            assert!(count > 0, "closed while the server still counted the connection");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// With four connections held open from one address, a fifth from it gets 503, and a
    /// slot freed by a closing connection can be used again.
    #[test]
    fn fifth_connection_from_one_peer_gets_503() {
        let share = start_share("peer-cap", test_config());
        let port = share.port();
        let held: Vec<TcpStream> = (0..4).map(|_| connect(port)).collect();

        let refused = get(port, "/");
        assert_eq!(refused.status, 503);
        assert_eq!(refused.header("Server"), Some(server_header_value().as_str()));
        assert_eq!(share.server.active_connections(), 4);

        drop(held);
        assert!(wait_until(Duration::from_secs(5), || share.server.active_connections() == 0));
        assert_eq!(get(port, "/").status, 200);
    }

    /// The total cap refuses a connection even when the per-peer cap would allow it.
    #[test]
    fn connection_over_the_total_cap_gets_503() {
        let config = ReadShareServerConfig {
            max_connections: 2,
            max_connections_per_peer: 4,
            ..test_config()
        };
        let share = start_share("total-cap", config);
        let port = share.port();
        let held: Vec<TcpStream> = (0..2).map(|_| connect(port)).collect();

        assert_eq!(get(port, "/").status, 503);
        drop(held);
        assert!(wait_until(Duration::from_secs(5), || share.server.active_connections() == 0));
        assert_eq!(get(port, "/").status, 200);
    }

    /// Many requests in a row from one address never trip the per-peer cap.
    #[test]
    fn sequential_requests_never_hit_the_cap() {
        let share = start_share("sequential", test_config());
        for _ in 0..40 {
            assert_eq!(get(share.port(), "/").status, 200);
        }
    }

    /// Stop returns quickly while a transfer is stalled, the port refuses connections
    /// immediately, and a new server can bind it straight away.
    #[test]
    fn stop_closes_the_port_without_waiting_for_transfers() {
        let mut share = start_share("stop", test_config());
        create_huge_sparse_file(&share.root.join("huge.bin"));
        let port = share.port();
        let _stalled = start_stalled_download(port, "/huge.bin");

        let started = Instant::now();
        share.server.stop();
        assert!(started.elapsed() < Duration::from_secs(1), "stop waited for the transfer");
        let refused = TcpStream::connect(("127.0.0.1", port));
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::ConnectionRefused);

        let mut replacement =
            start_read_share_server(&share.root, port, storage_always_available(), test_config())
                .unwrap();
        assert_eq!(replacement.port(), port);
        assert_eq!(get(port, "/").status, 200);
        replacement.stop();

        // The stalled transfer notices the stop flag long before its 10 s chunk deadline.
        assert!(wait_until(Duration::from_secs(2), || share.server.active_connections() == 0));
        // Stopping twice is harmless.
        share.server.stop();
    }

    /// A file truncated mid-transfer yields a short body and a closed connection.
    #[test]
    fn truncated_file_ends_the_transfer_short() {
        let share = start_share("truncate", test_config());
        let path = share.root.join("huge.bin");
        create_huge_sparse_file(&path);

        let mut download = start_stalled_download(share.port(), "/huge.bin");
        // The server has announced the full length and is blocked on this idle reader.
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();

        let started = Instant::now();
        let received = read_until_closed(&mut download).len() as u64;
        assert!(received < HUGE_FILE_BYTES, "the body was padded to the announced length");
        assert!(started.elapsed() < Duration::from_secs(9), "the connection was not closed");
        assert!(wait_until(Duration::from_secs(2), || share.server.active_connections() == 0));
    }

    /// A file that grows after it was opened is cut off at the announced length.
    #[test]
    fn announced_length_is_never_exceeded() {
        let share = start_share("exact", test_config());
        let (reader, mut writer) = {
            let path = share.root.join("grow.bin");
            std::fs::write(&path, vec![b'a'; 1000]).unwrap();
            let root = open_root(&share.root).unwrap();
            let entry = open_beneath(root.as_fd(), b"/grow.bin").unwrap();
            (entry, std::fs::OpenOptions::new().append(true).open(&path).unwrap())
        };
        // Grow the file between the fstat and the read, as a running backup would.
        writer.write_all(&vec![b'b'; 5000]).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server_side, _) = listener.accept().unwrap();
        let state = Shared {
            root: share.root.clone(),
            storage_available: storage_always_available(),
            config: test_config(),
            hostname: String::new(),
            stop: AtomicBool::new(false),
            connections: Mutex::new(ConnectionTable::default()),
        };
        send_response(&mut server_side, file_response(reader), true, &state).unwrap();
        drop(server_side);
        let reply = parse_reply(&read_until_closed(&mut client));
        assert_eq!(reply.header("Content-Length"), Some("1000"));
        assert_eq!(reply.body, vec![b'a'; 1000]);
    }

    /// Starting a second server on a port already in use is an error.
    #[test]
    fn second_server_on_the_same_port_fails() {
        let share = start_share("in-use", test_config());
        let second = start_read_share_server(
            &share.root,
            share.port(),
            storage_always_available(),
            test_config(),
        );
        assert!(matches!(second, Err(BackrError::Io(_))));
        // The first server is unaffected.
        assert_eq!(get(share.port(), "/").status, 200);
    }

    /// With the root directory removed after start, requests get 503; they are served
    /// again once it is back, because the root is re-opened per request.
    #[test]
    fn missing_root_is_503() {
        let share = start_share("noroot", test_config());
        assert_eq!(get(share.port(), "/").status, 200);
        std::fs::remove_dir_all(&share.root).unwrap();
        let reply = get(share.port(), "/");
        assert_eq!(reply.status, 503);
        assert_eq!(reply.text(), "Backup storage is not available.\n");
        assert_eq!(get(share.port(), "/any/file").status, 503);
        std::fs::create_dir_all(&share.root).unwrap();
        assert_eq!(get(share.port(), "/").status, 200);
    }

    /// With the injected storage check reporting the mount gone, requests get 503 even
    /// though the (empty mount-point) directory exists.
    #[test]
    fn storage_check_reporting_unavailable_is_503() {
        let root = make_temp_dir("mount-gone");
        std::fs::write(root.join("file.txt"), b"x").unwrap();
        let mounted = Arc::new(AtomicBool::new(true));
        let check: StorageCheck = {
            let mounted = Arc::clone(&mounted);
            Arc::new(move || mounted.load(Ordering::Relaxed))
        };
        let server = start_read_share_server(&root, 0, check, test_config()).unwrap();
        let share = TestShare { root, server };

        assert_eq!(get(share.port(), "/").status, 200);
        mounted.store(false, Ordering::Relaxed);
        assert_eq!(get(share.port(), "/").status, 503);
        assert_eq!(get(share.port(), "/file.txt").status, 503);
        assert_eq!(fetch_with(share.port(), "HEAD", "/", "").status, 503);
        mounted.store(true, Ordering::Relaxed);
        assert_eq!(get(share.port(), "/file.txt").status, 200);
    }

    /// Dropping the handle stops the server.
    #[test]
    fn dropping_the_handle_closes_the_port() {
        let root = make_temp_dir("drop");
        let server =
            start_read_share_server(&root, 0, storage_always_available(), test_config()).unwrap();
        let port = server.port();
        assert_ne!(port, 0);
        drop(server);
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        std::fs::remove_dir_all(&root).ok();
    }
}
