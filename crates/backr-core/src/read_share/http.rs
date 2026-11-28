/*
 * Purpose: The HTTP wire format of the read share: request-head parsing and response-head writing.
 * Role: Pure byte-in / byte-out helpers used by `server.rs`. Parsing is delegated to `httparse`;
 *       this file only extracts the handful of facts the server acts on (method, path without
 *       query, `Host`, whether HTML is accepted) and applies the `Host` allow-list that defeats
 *       DNS rebinding. The response writer is the single place a response head is assembled, so
 *       the fixed hardening headers (`Server`, `X-Content-Type-Options`, `Connection: close`)
 *       are on every response and no `Access-Control-*` header can ever appear. Nothing here
 *       touches the filesystem or a socket.
 */

use std::net::{Ipv4Addr, Ipv6Addr};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};

/// Product token that starts the `Server` header of every read-share response.
pub const SERVER_PRODUCT: &str = "backr-read-share";

/// Largest number of request headers the parser accepts; a head with more is malformed.
const MAX_REQUEST_HEADERS: usize = 64;

/// Bytes left as they are when a path is percent-encoded: ASCII letters and digits (kept by
/// `NON_ALPHANUMERIC` itself), the URL "unreserved" marks, and the path separator.
const PATH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

/// Request method, reduced to what the server distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `GET`: head and body are sent.
    Get,
    /// `HEAD`: only the head is sent.
    Head,
    /// Any other method; answered with 405.
    Other,
}

/// The facts of a request head the server acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    /// Request method.
    pub method: Method,
    /// Request path exactly as received (still percent-encoded), with the query string removed.
    pub raw_path: Vec<u8>,
    /// How the `Host` header was supplied.
    pub host: HostHeader,
    /// True when an `Accept` header mentions `text/html` (a browser asking for a page).
    pub accepts_html: bool,
}

/// The `Host` header of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostHeader {
    /// No `Host` header was sent.
    Missing,
    /// More than one `Host` header was sent, or its value is not text.
    Invalid,
    /// Exactly one `Host` header with this value (surrounding whitespace removed).
    Value(String),
}

/// Outcome of trying to parse the bytes received so far as a request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadParse {
    /// The head is complete and well formed.
    Complete(RequestHead),
    /// The head is not finished yet; more bytes are needed.
    Partial,
    /// The bytes are not a valid HTTP/1.x request head.
    Invalid,
}

/// Status of a response. Only the statuses the read share can produce exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 200: a listing or a file follows.
    Ok,
    /// 301: a directory was requested without its trailing slash.
    MovedPermanently,
    /// 400: the request head or path is malformed.
    BadRequest,
    /// 403: the `Host` is not allowed, or the entry must not be served.
    Forbidden,
    /// 404: nothing exists at the path.
    NotFound,
    /// 405: the method is neither `GET` nor `HEAD`.
    MethodNotAllowed,
    /// 431: the request head exceeds the size limit.
    HeadTooLarge,
    /// 500: a directory could not be read after it was opened.
    InternalError,
    /// 503: a connection cap is reached, or the backup storage is not available.
    ServiceUnavailable,
}

impl Status {
    /// Returns the numeric status code.
    ///
    /// # Returns
    ///
    /// The three-digit HTTP status code of this status.
    pub fn code(self) -> u16 {
        match self {
            Status::Ok => 200,
            Status::MovedPermanently => 301,
            Status::BadRequest => 400,
            Status::Forbidden => 403,
            Status::NotFound => 404,
            Status::MethodNotAllowed => 405,
            Status::HeadTooLarge => 431,
            Status::InternalError => 500,
            Status::ServiceUnavailable => 503,
        }
    }

    /// Returns the reason phrase sent on the status line.
    ///
    /// # Returns
    ///
    /// The standard reason phrase of this status.
    pub fn reason(self) -> &'static str {
        match self {
            Status::Ok => "OK",
            Status::MovedPermanently => "Moved Permanently",
            Status::BadRequest => "Bad Request",
            Status::Forbidden => "Forbidden",
            Status::NotFound => "Not Found",
            Status::MethodNotAllowed => "Method Not Allowed",
            Status::HeadTooLarge => "Request Header Fields Too Large",
            Status::InternalError => "Internal Server Error",
            Status::ServiceUnavailable => "Service Unavailable",
        }
    }
}

/// Everything that varies between two response heads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    /// Response status.
    pub status: Status,
    /// Value of `Content-Type`.
    pub content_type: &'static str,
    /// Value of `Content-Length`: the exact number of body bytes of the `GET` response.
    pub content_length: u64,
    /// Additional headers (`Allow`, `Location`, `Content-Disposition`), in order.
    pub extra_headers: Vec<(&'static str, String)>,
}

/// Returns the value of the `Server` header every response carries.
///
/// # Returns
///
/// `backr-read-share/<version>`, which clients use to tell a Backr share from any other
/// service on the port.
pub fn server_header_value() -> String {
    // crate::version(): the workspace version string compiled into this build.
    format!("{SERVER_PRODUCT}/{}", crate::version())
}

/// Parses the bytes received so far as an HTTP/1.x request head.
///
/// # Inputs
///
/// * `received` — every byte read from the connection so far; bytes after the end of the
///   head (the start of a body) are ignored.
///
/// # Returns
///
/// [`HeadParse::Complete`] with the extracted facts, [`HeadParse::Partial`] when the blank
/// line ending the head has not arrived, or [`HeadParse::Invalid`] for anything `httparse`
/// rejects (including more than 64 headers).
pub fn parse_request_head(received: &[u8]) -> HeadParse {
    let mut header_slots = [httparse::EMPTY_HEADER; MAX_REQUEST_HEADERS];
    let mut request = httparse::Request::new(&mut header_slots);
    // httparse::Request::parse(bytes): fills `request` from the bytes; returns Complete(len)
    // once the terminating blank line is present, Partial before that, or a parse error.
    match request.parse(received) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => return HeadParse::Partial,
        Err(_) => return HeadParse::Invalid,
    }
    let (Some(method), Some(target)) = (request.method, request.path) else {
        return HeadParse::Invalid;
    };
    HeadParse::Complete(RequestHead {
        method: classify_method(method),
        raw_path: strip_query(target.as_bytes()).to_vec(),
        host: extract_host(request.headers),
        accepts_html: accepts_html(request.headers),
    })
}

/// Maps a method token onto the three cases the server distinguishes.
///
/// # Inputs
///
/// * `method` — the method token from the request line (case-sensitive, per HTTP).
///
/// # Returns
///
/// [`Method::Get`], [`Method::Head`], or [`Method::Other`].
fn classify_method(method: &str) -> Method {
    match method {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        _ => Method::Other,
    }
}

/// Removes the query string from a request target.
///
/// # Inputs
///
/// * `target` — the raw request target, for example `/dir/?x=1`.
///
/// # Returns
///
/// The bytes before the first `?` (the whole target when there is none). A literal question
/// mark inside a name arrives as `%3F` and is therefore untouched.
fn strip_query(target: &[u8]) -> &[u8] {
    match target.iter().position(|byte| *byte == b'?') {
        Some(query_start) => &target[..query_start],
        None => target,
    }
}

/// Finds the `Host` header among the parsed headers.
///
/// # Inputs
///
/// * `headers` — the headers `httparse` extracted.
///
/// # Returns
///
/// [`HostHeader::Missing`] for none, [`HostHeader::Invalid`] for several or a non-UTF-8
/// value, otherwise the trimmed value.
fn extract_host(headers: &[httparse::Header<'_>]) -> HostHeader {
    let mut host_values = headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("host"))
        .map(|header| header.value);
    let Some(first) = host_values.next() else {
        return HostHeader::Missing;
    };
    // Two Host headers are how request-smuggling and rebinding tricks disagree with a
    // front end about which host is meant; refuse rather than pick one.
    if host_values.next().is_some() {
        return HostHeader::Invalid;
    }
    match std::str::from_utf8(first) {
        Ok(text) => HostHeader::Value(text.trim().to_string()),
        Err(_) => HostHeader::Invalid,
    }
}

/// Decides whether the client asked for an HTML page.
///
/// # Inputs
///
/// * `headers` — the headers `httparse` extracted.
///
/// # Returns
///
/// `true` when any `Accept` header contains `text/html` (case-insensitive). Browsers send
/// it; `curl` and the Backr CLI do not, so they get JSON.
fn accepts_html(headers: &[httparse::Header<'_>]) -> bool {
    headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("accept"))
        .any(|header| {
            // from_utf8_lossy: text view of the value; invalid bytes cannot match the needle.
            String::from_utf8_lossy(header.value)
                .to_ascii_lowercase()
                .contains("text/html")
        })
}

/// Applies the `Host` allow-list that defeats DNS rebinding.
///
/// A page on some attacker-controlled name that re-resolves to the host's address still
/// sends that name in `Host`, so only names an attacker cannot register are accepted.
///
/// # Inputs
///
/// * `host` — the `Host` header value, with or without a `:port` suffix.
/// * `machine_hostname` — this machine's short hostname.
///
/// # Returns
///
/// `true` for an IPv4 or bracketed IPv6 literal, `localhost`, the machine's hostname, or
/// the hostname with `.local` appended (names compared case-insensitively); `false` for
/// everything else, including an empty value or a malformed port.
pub fn is_host_allowed(host: &str, machine_hostname: &str) -> bool {
    let Some(name) = strip_port(host) else {
        return false;
    };
    if let Some(bracketed) = name.strip_prefix('[') {
        return bracketed
            .strip_suffix(']')
            .is_some_and(|literal| literal.parse::<Ipv6Addr>().is_ok());
    }
    if name.parse::<Ipv4Addr>().is_ok() || name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if machine_hostname.is_empty() {
        return false;
    }
    name.eq_ignore_ascii_case(machine_hostname)
        || name.eq_ignore_ascii_case(&format!("{machine_hostname}.local"))
}

/// Splits an optional `:port` suffix off a `Host` value.
///
/// # Inputs
///
/// * `host` — the `Host` header value.
///
/// # Returns
///
/// The host part (an IPv6 literal keeps its brackets), or `None` when the value is empty
/// or the port is not one to five decimal digits.
fn strip_port(host: &str) -> Option<&str> {
    // In `[::1]:80` only a colon after the closing bracket separates the port.
    let search_from = host.rfind(']').map_or(0, |bracket| bracket + 1);
    let Some(colon) = host[search_from..].rfind(':') else {
        return (!host.is_empty()).then_some(host);
    };
    let (name, port) = host.split_at(search_from + colon);
    let digits = &port[1..];
    let is_port = (1..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
    (is_port && !name.is_empty()).then_some(name)
}

/// Percent-encodes decoded path bytes for use in a URL path.
///
/// Used for every `href` in a listing and for the `Location` of a redirect, so neither can
/// carry a control byte, a quote, a colon, or anything else with meaning in HTML or a header.
///
/// # Inputs
///
/// * `decoded_path` — raw path bytes (names need not be UTF-8); `/` separates segments.
///
/// # Returns
///
/// ASCII text in which only letters, digits, `-`, `.`, `_`, `~`, and `/` are literal.
pub fn percent_encode_path(decoded_path: &[u8]) -> String {
    // percent_encode(bytes, set): lazily encodes every byte in `set` (and every non-ASCII
    // byte) as `%XX`; `to_string` collects the result.
    percent_encoding::percent_encode(decoded_path, PATH_ENCODE_SET).to_string()
}

/// Serializes a response head, ending with the blank line.
///
/// # Inputs
///
/// * `head` — status, content type, body length, and any additional headers.
///
/// # Returns
///
/// The bytes to send before the body. Every head carries exactly one `Server` header,
/// `X-Content-Type-Options: nosniff`, `Connection: close`, and `Content-Length`.
pub fn render_response_head(head: &ResponseHead) -> Vec<u8> {
    let mut text = format!(
        "HTTP/1.1 {} {}\r\n\
         Server: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n",
        head.status.code(),
        head.status.reason(),
        server_header_value(),
        head.content_type,
        head.content_length,
    );
    for (name, value) in &head.extra_headers {
        text.push_str(name);
        text.push_str(": ");
        text.push_str(&without_control_characters(value));
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    text.into_bytes()
}

/// Removes control characters from a header value.
///
/// Every value passed in is already built from constants or percent-encoded text; this is
/// the last line of defence that makes header injection structurally impossible.
///
/// # Inputs
///
/// * `value` — the header value as built by the caller.
///
/// # Returns
///
/// The value without CR, LF, or any other control character.
fn without_control_characters(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a head that must be complete.
    ///
    /// # Inputs
    ///
    /// * `raw` — the request head bytes.
    ///
    /// # Returns
    ///
    /// The parsed head; panics when parsing does not complete.
    fn parse_complete(raw: &[u8]) -> RequestHead {
        match parse_request_head(raw) {
            HeadParse::Complete(head) => head,
            other => panic!("expected a complete head, got {other:?}"),
        }
    }

    /// A plain GET yields its method, path, and host.
    #[test]
    fn parses_a_simple_get() {
        let head = parse_complete(b"GET /Backr/ HTTP/1.1\r\nHost: 192.168.1.42:22257\r\n\r\n");
        assert_eq!(head.method, Method::Get);
        assert_eq!(head.raw_path, b"/Backr/");
        assert_eq!(head.host, HostHeader::Value("192.168.1.42:22257".into()));
        assert!(!head.accepts_html);
    }

    /// HEAD and every other method are classified; method names are case-sensitive.
    #[test]
    fn classifies_methods() {
        let cases: [(&[u8], Method); 6] = [
            (b"HEAD / HTTP/1.1\r\n\r\n", Method::Head),
            (b"POST / HTTP/1.1\r\n\r\n", Method::Other),
            (b"PUT / HTTP/1.1\r\n\r\n", Method::Other),
            (b"DELETE / HTTP/1.1\r\n\r\n", Method::Other),
            (b"PATCH / HTTP/1.1\r\n\r\n", Method::Other),
            (b"get / HTTP/1.1\r\n\r\n", Method::Other),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse_complete(raw).method, expected);
        }
    }

    /// The query string is dropped; an encoded question mark stays part of the path.
    #[test]
    fn strips_the_query_string() {
        let head = parse_complete(b"GET /dir/?x=1&y=/../ HTTP/1.1\r\nHost: a\r\n\r\n");
        assert_eq!(head.raw_path, b"/dir/");
        let head = parse_complete(b"GET /a%3Fb HTTP/1.1\r\nHost: a\r\n\r\n");
        assert_eq!(head.raw_path, b"/a%3Fb");
    }

    /// An unfinished head is partial; bytes after a finished head are ignored.
    #[test]
    fn reports_partial_and_ignores_body_bytes() {
        assert_eq!(parse_request_head(b""), HeadParse::Partial);
        assert_eq!(parse_request_head(b"GET / HTTP/1.1\r\nHost: a\r\n"), HeadParse::Partial);
        let head = parse_complete(b"POST / HTTP/1.1\r\nHost: a\r\n\r\nbody bytes");
        assert_eq!(head.method, Method::Other);
    }

    /// Garbage and a head with too many headers are invalid.
    #[test]
    fn rejects_malformed_heads() {
        assert_eq!(parse_request_head(b"\x00\x01\x02\r\n\r\n"), HeadParse::Invalid);
        assert_eq!(parse_request_head(b"GET /\r\n\r\n"), HeadParse::Invalid);
        let mut many = b"GET / HTTP/1.1\r\n".to_vec();
        for index in 0..=MAX_REQUEST_HEADERS {
            many.extend_from_slice(format!("X-{index}: v\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\n");
        assert_eq!(parse_request_head(&many), HeadParse::Invalid);
    }

    /// A missing Host header and a duplicated one are both reported as such.
    #[test]
    fn reports_missing_and_duplicate_host() {
        assert_eq!(parse_complete(b"GET / HTTP/1.1\r\n\r\n").host, HostHeader::Missing);
        let twice = parse_complete(b"GET / HTTP/1.1\r\nHost: a\r\nhost: b\r\n\r\n");
        assert_eq!(twice.host, HostHeader::Invalid);
    }

    /// `Accept` mentioning text/html, in any case and position, selects HTML.
    #[test]
    fn detects_html_accept() {
        let browser = parse_complete(
            b"GET / HTTP/1.1\r\nHost: a\r\nAccept: text/plain, Text/HTML;q=0.9, */*\r\n\r\n",
        );
        assert!(browser.accepts_html);
        let curl = parse_complete(b"GET / HTTP/1.1\r\nHost: a\r\nAccept: */*\r\n\r\n");
        assert!(!curl.accepts_html);
        let json = parse_complete(b"GET / HTTP/1.1\r\nHost: a\r\nAccept: application/json\r\n\r\n");
        assert!(!json.accepts_html);
    }

    /// IP literals, localhost, and the machine's own names pass the allow-list.
    #[test]
    fn host_allow_list_accepts_local_names() {
        let allowed = [
            "127.0.0.1",
            "127.0.0.1:22257",
            "192.168.1.42:22257",
            "[::1]",
            "[::1]:22257",
            "[fe80::1]:80",
            "localhost",
            "LOCALHOST:22257",
            "archbox",
            "ArchBox:22257",
            "archbox.local",
            "ARCHBOX.LOCAL:22257",
        ];
        for host in allowed {
            assert!(is_host_allowed(host, "archbox"), "{host} should be allowed");
        }
    }

    /// Any other name, and every malformed value, fails the allow-list.
    #[test]
    fn host_allow_list_rejects_everything_else() {
        let rejected = [
            "",
            "evil.example",
            "evil.example:22257",
            "archbox.evil.example",
            "archbox.local.evil.example",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "archbox.local.",
            "archbox:",
            "archbox:port",
            "archbox:123456",
            ":22257",
            "[::1",
            "[evil.example]",
            "::1",
            "127.0.0.1:80:80",
        ];
        for host in rejected {
            assert!(!is_host_allowed(host, "archbox"), "{host:?} should be rejected");
        }
        // An unknown machine hostname must not turn the empty name or `.local` into a match.
        assert!(!is_host_allowed(".local", ""));
    }

    /// Path encoding keeps separators and unreserved bytes, and encodes everything else.
    #[test]
    fn percent_encodes_paths() {
        assert_eq!(percent_encode_path(b"/Backr/a-b_c.d~e/"), "/Backr/a-b_c.d~e/");
        assert_eq!(percent_encode_path(b"/a b/"), "/a%20b/");
        assert_eq!(percent_encode_path(b"/javascript:alert(1)"), "/javascript%3Aalert%281%29");
        assert_eq!(percent_encode_path(b"/a\"b<c>"), "/a%22b%3Cc%3E");
        assert_eq!(percent_encode_path(b"/x\r\nSet-Cookie: a=b"), "/x%0D%0ASet-Cookie%3A%20a%3Db");
        assert_eq!(percent_encode_path(b"/caf\xe9/50%/a#b?c"), "/caf%E9/50%25/a%23b%3Fc");
    }

    /// The rendered head has the status line, the fixed headers once each, and the extras.
    #[test]
    fn renders_a_complete_response_head() {
        let rendered = String::from_utf8(render_response_head(&ResponseHead {
            status: Status::MethodNotAllowed,
            content_type: "text/plain; charset=utf-8",
            content_length: 19,
            extra_headers: vec![("Allow", "GET, HEAD".into())],
        }))
        .unwrap();
        assert!(rendered.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        assert!(rendered.ends_with("\r\n\r\n"));
        let server_line = format!("Server: backr-read-share/{}\r\n", crate::version());
        assert_eq!(rendered.matches("Server:").count(), 1);
        assert!(rendered.contains(&server_line));
        assert!(rendered.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(rendered.contains("Connection: close\r\n"));
        assert!(rendered.contains("Content-Length: 19\r\n"));
        assert!(rendered.contains("Allow: GET, HEAD\r\n"));
        assert!(!rendered.to_ascii_lowercase().contains("access-control"));
    }

    /// A header value can never smuggle a line break into the head.
    #[test]
    fn header_values_lose_control_characters() {
        let rendered = String::from_utf8(render_response_head(&ResponseHead {
            status: Status::MovedPermanently,
            content_type: "text/plain; charset=utf-8",
            content_length: 0,
            extra_headers: vec![("Location", "/a\r\nSet-Cookie: x=1".into())],
        }))
        .unwrap();
        assert!(rendered.contains("Location: /aSet-Cookie: x=1\r\n"));
        assert!(!rendered.contains("\r\nSet-Cookie"));
    }

    /// Every status has a distinct code and a non-empty reason phrase.
    #[test]
    fn statuses_have_codes_and_reasons() {
        let statuses = [
            (Status::Ok, 200),
            (Status::MovedPermanently, 301),
            (Status::BadRequest, 400),
            (Status::Forbidden, 403),
            (Status::NotFound, 404),
            (Status::MethodNotAllowed, 405),
            (Status::HeadTooLarge, 431),
            (Status::InternalError, 500),
            (Status::ServiceUnavailable, 503),
        ];
        for (status, code) in statuses {
            assert_eq!(status.code(), code);
            assert!(!status.reason().is_empty());
        }
    }
}
