---
title: "feat: Opt-in read-only network share on the backup host"
type: feat
date: 2026-11-28
---

# feat: Opt-in read-only network share on the backup host

## Summary

The backup host gains an opt-in HTTP service on its own port that lets any device on the local network list and download snapshot files without an SSH key or access code.
The service is read-only by construction, off by default, and toggled from the host app or the `backr` CLI on the host.
The work ends with a tagged release so the host and clients pick it up through `backr update`.

---

## Problem Frame

Snapshots are reachable only over SSH with the paired key.
Reading a backed-up file from any other device means installing Backr and pairing, or copying a private key around.
The user wants a second, keyless path that can only read, exposed as a plain network port, and switchable so the exposure is a deliberate choice.

The host at `192.168.1.42` already runs `backrd` as the desktop user's `systemd --user` service, has no active firewall, and stores snapshots world-readable under `/srv/backr/<project>/<UTC-timestamp>/`.
No new process or privilege is needed to serve them.

Two facts about that host shape the design:

- Every paired laptop can write into `backup_root` over SSH as `backr`, so the content being served is not trusted by the server. A paired machine can plant a symlink, a FIFO, or swap a path between check and open.
- `backrd` runs as the desktop user, so anything that escapes `backup_root` exposes that user's home directory to the whole network.

---

## Requirements

**Read-only service**

- R1. When enabled, the host serves the contents of `backup_root` over HTTP on a dedicated TCP port on all IPv4 interfaces, and answers only peers with a private, link-local, or loopback address.
- R2. The service accepts only `GET` and `HEAD`. Every other method returns 405 and touches nothing on disk.
- R3. No credential is required: no key, no code, no pairing.
- R4. Nothing outside `backup_root` is ever served, including through `..` segments, percent-encoded traversal, symlinks, or a path swapped while a request is in flight.
- R5. A directory request returns a listing; a regular-file request returns the file's bytes with its size. Anything else on disk (symlink, FIFO, socket, device) is listed but never opened.
- R6. Listings are readable in a browser and parseable by tools.
- R16. One device with stalled or slow connections cannot make the share unavailable to other devices. Turning the share off closes the port before the call returns, and any transfer still open ends within 15 seconds.
- R17. A web page open in a browser on the network cannot read the share through that browser.

**Toggle**

- R7. The service is off by default and stays off after an upgrade until someone turns it on.
- R8. The host app offers the toggle during first-run setup and in host settings. A host that already has backups, and so never sees the setup guide again, gets a one-time notice on its dashboard pointing at the toggle.
- R9. The toggle takes effect immediately, without restarting `backrd`, and survives a daemon restart. After a reboot the share returns when `backrd` starts, which on the current install is when the desktop user logs in.
- R10. Wherever the toggle appears, the UI states that every device on the network can read all backed-up files, including secrets and dotfiles, while it is on.
- R11. When the port cannot be bound, enabling fails with a visible error and the setting stays off.
- R18. Status distinguishes "on and serving", "on but backup storage is not available", "on but failed to start", and "off".

**Reading from other machines**

- R12. `backr share ls` and `backr share get` read from a host's share over HTTP with no key and no daemon involvement.
- R13. `backr share on|off|status` controls the toggle on the host from a shell.
- R14. The client app's settings show the host's read address and whether it currently answers. The client cannot change the toggle.

**Release**

- R15. The change ships as a tagged GitHub Release that `backr update` can install.

---

## Key Technical Decisions

- KTD1. **Serve from the host's `backrd`, not a new binary.** `backrd` already runs on the host as a user service and already answers host-mode IPC (`host_list_snapshot_projects` and friends). A fourth binary would need its own installer, service unit, and release asset name.
- KTD2. **A small purpose-built server on `std::net::TcpListener`, with `httparse` for the request head. Not `tiny_http`.** The pairing listener uses `tiny_http`, but it gives no access to the socket, so there is no write timeout, no way to drop a stalled transfer, and `Server::unblock` wakes one thread only. Owning the socket gives a read deadline for the request head, a wall-clock deadline per chunk written (KTD13), a stop flag checked between chunks, and an accept loop that exits on its own. `httparse` is already in `Cargo.lock`. The server speaks one request per connection (`Connection: close`), reads at most 8 KiB of request head within 5 seconds, and ignores any request body. `hyper` on the daemon's Tokio runtime was also considered: it offers the same timeouts, but the descriptor walk and file reads are blocking, it would add direct async dependencies to `backr-core`, and the server would stop being testable as plain synchronous code.
- KTD3. **Read-only by construction.** The server module contains no code path that opens a file for writing, and the method check is the first thing each request hits. R2 holds because write handling does not exist, not because it is filtered.
- KTD4. **Containment by descriptor, never by path string.** The server opens `backup_root` once per request as a directory descriptor, then walks the decoded segments with `openat(..., O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)`, so no symlink is ever followed at any depth. It then `fstat`s the final descriptor and serves that same descriptor. Check and use are the same object, so a swap between them cannot redirect the read. Symlinks are therefore not served at all, including ones that point inside the root; they appear in listings as kind `symlink` with no link. `libc` and `rustix` are both already in `Cargo.lock`; use `rustix` (with its `fs` feature) for the safe wrappers.
- KTD5. **Default port 22257, overridable in the settings file.** A fixed port keeps the address stable for scripts, bookmarks, and the client-side probe. 22257 spells BACKR on a phone keypad and collides with nothing registered.
- KTD6. **Settings live in the host user's `~/.config/backr/host_share.toml`.** `/etc/backr/host.toml` is root-owned and cached in a process-global `OnceLock`, so the GUI cannot write it and the daemon would not see changes. A separate user-writable file also keeps the host free of a client `config.toml`, which `resolve_shell_bootstrap` uses to tell client from setup mode. The share never reads its settings or `backup_root` through that `OnceLock`; see KTD11.
- KTD7. **Content negotiation for listings.** `Accept` containing `text/html` gets a minimal HTML index; anything else gets JSON. One URL space serves browsers, `curl`, and the CLI (R6). Each JSON entry carries a ready-made `href`: root-absolute (it starts with `/`) and percent-encoded from the raw name bytes, so clients never build URLs from raw names and a name such as `javascript:x` can never be read as a scheme.
- KTD8. **The CLI reads over HTTP directly with `ureq`.** `ureq` is already in `backr-core` for the updater. Going through the daemon would route keyless reads back over the IPC and SSH path this feature exists to bypass. The host address defaults to `remote.host` from `config.toml` and is overridable with `--host` and `--port`, so the command also works on an unpaired machine.
- KTD9. **File permissions are not a safeguard.** On the real host, snapshot files are mode 664 and directories 775, so `.env` files, private keys, and `.claude` directories inside projects are all served. A file the daemon user cannot open returns 403, but nothing relies on that. The only controls are the toggle and the R10 warning.
- KTD10. **Every response carries `Server: backr-read-share/<version>`.** The client probe (R14) and `backr share` use it to tell a Backr share from any other service on that port. Because the server writes its own response head (KTD2), this is the only `Server` header.
- KTD11. **`backup_root` is resolved fresh, and injected.** `resolve_host_dashboard_marker` caches `None` forever when `backup_root` is not a directory at daemon start, and returns `None` in that case even uncached. The share gets its own lookup that returns the parsed marker whether or not the directory exists, used at enable time and at daemon start, and the server takes `backup_root` as a parameter. A machine with a marker is a host even when its storage is missing. Each request re-opens the root. Storage counts as not available, returning 503 and showing in status (R18), in two cases: the root cannot be opened, or the root was a mount point when the share was enabled and no longer is. "Mount point" means its device number differs from its parent's; the answer is recorded in `host_share.toml` at enable time. On the real host `/srv/backr` is the disk's mount point, so the directory exists either way and only the second case can occur. The mount check is a function the controller is given, so tests can fake it.
- KTD12. **Browser hardening.** Requests whose `Host` header is not an IP literal, `localhost`, or this machine's hostname (bare or `.local`) get 403, which defeats DNS rebinding. No `Access-Control-*` header is ever sent. Every response carries `X-Content-Type-Options: nosniff`. Files are sent as `application/octet-stream` with a bare `Content-Disposition: attachment` and no filename parameter, so a backed-up HTML file never renders in the share's origin and no file name ever enters a header (R17). The only request-derived header value is the 301 `Location`, which is rebuilt by percent-encoding the decoded path, so it cannot contain CR, LF, or any other control byte. A client that addresses the host by some other DNS name gets this 403; the CLI reports it as "host name not accepted, use the IP address".
- KTD13. **Bounded concurrency, hard deadlines.** One thread per connection, capped at 16 in total and 4 per peer address; a connection over either cap gets 503 immediately. Files are streamed in 64 KiB chunks, and each chunk has a 15-second wall-clock deadline tracked by the server across partial writes, not a socket send timeout, so a reader that trickles bytes is dropped the same as one that stops. A missed deadline or a set stop flag ends the transfer. The accept loop is a non-blocking accept with a short sleep (about 100 ms), since `std::net::TcpListener` has no accept timeout. Stop sets the flag and joins the accept thread, so the port is closed before stop returns; it does not join transfer threads, which exit within one chunk deadline (R16).
- KTD14. **One lock around toggle and persist.** A single `std::sync::Mutex` in `DaemonState` guards start, stop, and the settings write, so two concurrent toggles cannot leave the file and the port disagreeing. Serve threads use only atomics and never touch a Tokio mutex. The IPC handler awaits the start or stop work in `spawn_blocking`, so the outcome of the bind is the IPC response itself. If the settings write fails, the call returns an `Io` error and status reports the real port state. No daemon event is broadcast: the GUI has no channel for events outside an in-flight request (`src-tauri/src/ipc_client.rs` opens a socket per call), so it re-fetches status instead (U4).
- KTD15. **Request and response types for the share IPC methods live in `backr-core`.** The daemon handler, the Tauri proxy, and the CLI all deserialize the same structs. Contract drift across this boundary is the repo's most common bug class.
- KTD16. **No new `ErrorKind`.** Calling a share method on a non-host returns `InvalidInput` with a message saying this machine is not a backup host. A bind failure returns `Io`. A new kind would need matching edits in three places for no behavioral gain.

---

## High-Level Technical Design

```mermaid
flowchart TB
  subgraph Host["Backup host"]
    GUI["backr-app (host mode)<br/>setup guide, settings, dashboard notice"]
    CLIH["backr share on / off / status"]
    D["backrd"]
    S["read-share server<br/>TcpListener, 0.0.0.0:22257"]
    F[("host_share.toml")]
    FS[("backup_root<br/>/srv/backr")]
    GUI -- IPC --> D
    CLIH -- IPC --> D
    D -- "start / stop" --> S
    D -- "load / save" --> F
    S -- "openat, read-only, no symlinks" --> FS
  end
  subgraph LAN["Any device on the network"]
    B["Browser / curl"]
    CLIC["backr share ls / get"]
    CD["client backrd<br/>probe for settings row"]
  end
  B -- "GET, HEAD" --> S
  CLIC -- "GET" --> S
  CD -- "HEAD /" --> S
```

Request handling, in order:

```mermaid
flowchart TB
  A[Connection accepted] --> PA{Peer address private, link-local, or loopback?}
  PA -- no --> DROP[Close without reply]
  PA -- yes --> Q{Under 16 total and 4 for this peer?}
  Q -- no --> E503a[503]
  Q -- yes --> H[Read head: 8 KiB, 5 s limit]
  H --> M{GET or HEAD?}
  M -- no --> E405[405, Allow: GET, HEAD]
  M -- yes --> HO{Host header allowed?}
  HO -- no --> E403a[403]
  HO -- yes --> P[Drop query string, percent-decode to bytes, split segments]
  P --> V{"Interior empty, '.', '..', or NUL segment?"}
  V -- yes --> E400[400]
  V -- no --> RT{Open backup_root}
  RT -- fails or mount gone --> E503b[503 storage not available]
  RT -- ok --> W[openat each segment, O_NOFOLLOW]
  W -- "missing" --> E404[404]
  W -- "symlink or no permission" --> E403b[403]
  W -- ok --> ST[fstat the descriptor]
  ST --> K{Type?}
  K -- directory, no trailing slash --> R301[301 to re-encoded path + '/']
  K -- directory --> L[Listing: HTML or JSON by Accept]
  K -- regular file --> B[Send exactly the stat'd length in chunks]
  K -- anything else --> E403b
```

URL space: the path maps one-to-one onto `backup_root`, so `/` lists projects, `/<project>/` lists snapshots, and `/<project>/<snapshot>/<path>` is a directory or file inside a snapshot.

The single empty segment produced by a leading or trailing slash is ignored; only an empty segment between two slashes is rejected.

A JSON listing carries the request path and one entry per child: `name` (lossy UTF-8 for display), `href` (root-absolute, percent-encoded from the raw bytes), `kind` (`dir`, `file`, `symlink`, `other`), `size`, and `modified`.
The HTML index shows the current path as a heading, a link to the parent directory, and one row per entry with name, human-readable size, and modified time. `symlink` and `other` entries are plain text, not links. Error responses carry a one-line plain-text body saying what happened.

Listings do not say whether a snapshot is still being written. Nothing on the host records that a backup finished: rsync writes straight into the final directory and the completion time lives in the client's config.

A file that shrinks or grows mid-transfer still sends exactly the `Content-Length` it announced, or the connection closes short; the client treats a short body as a failure.

---

## Implementation Units

### U1. Read-share settings, shared types, and safe open

- **Goal:** The pure logic the server depends on: persisted settings, the IPC types, and the descriptor walk.
- **Requirements:** R4, R5, R7, R9
- **Dependencies:** none
- **Files:**
  - `Cargo.toml` (add `percent-encoding`, `httparse`, `rustix`, `if-addrs` to `[workspace.dependencies]`; all four are already in `Cargo.lock`)
  - `crates/backr-core/Cargo.toml` (take those four)
  - `crates/backr-core/src/read_share/mod.rs` (new; module docs and re-exports)
  - `crates/backr-core/src/read_share/settings.rs` (new; tests colocated)
  - `crates/backr-core/src/read_share/types.rs` (new; status, set-request, probe-result structs per KTD15)
  - `crates/backr-core/src/read_share/safe_open.rs` (new; tests colocated)
  - `crates/backr-core/src/host_config.rs` (add an uncached marker lookup that skips the directory check, per KTD11; test colocated)
  - `crates/backr-core/src/lib.rs` (register module, extend header comment)
- **Approach:** Settings hold `enabled` (default false), `port` (default 22257), `root_was_mount_point` (default false, KTD11), and `notice_dismissed` (default false, U4) with `#[serde(default)]` on every field. The load and save functions take the file path as a parameter; a thin wrapper derives the default path from `config::config_path()` and creates the directory on save. A missing file yields defaults. A file that exists but cannot be parsed yields defaults and a flag that status reports, so a broken file is visible instead of silently reading as "off". Safe open implements KTD4 as one function from a root directory descriptor and raw request-path bytes to an open descriptor plus its `fstat`, or a typed rejection (bad request, not found, forbidden).
- **Patterns to follow:** `validate_relative_path` in `crates/backr-core/src/backup/validate.rs` for segment rules; the atomic write in `save_config` in `crates/backr-core/src/config.rs`; `std::env::temp_dir()` for test directories, as elsewhere in `backr-core` (no `tempfile` dependency there).
- **Test scenarios:**
  - Missing settings file loads as disabled on port 22257.
  - Save then load round-trips `enabled = true` and a custom port.
  - A settings file with only `enabled = true` loads with the default port.
  - Malformed TOML loads as defaults with the unreadable flag set.
  - Empty path opens the root directory.
  - `Backr/2026-11-28_14-37-34/Cargo.toml` opens that regular file under a temp root.
  - `Submissions%20(Copy)/` opens the directory with the space and parentheses.
  - Names `RC-Car.`, `.claude`, `a#b`, `a?b`, `50%`, and a non-UTF-8 name each open when percent-encoded.
  - `../etc/passwd` and `a/%2e%2e/%2e%2e/etc/passwd` are rejected as bad requests.
  - A path containing `%00` is rejected.
  - A symlink inside the root pointing outside it is forbidden.
  - A symlink inside the root pointing to a file inside it is also forbidden.
  - A directory symlink in the middle of a path is forbidden.
  - A FIFO opens without blocking and reports a non-regular type.
  - A nonexistent path reports not-found, distinct from forbidden.
  - `dir/` and `dir` open the same directory; `a//b` is rejected.
  - The uncached marker lookup returns the marker for a `backup_root` that does not exist.
  - Swap race: one thread repeatedly replaces a regular file with a symlink to a file outside the root while another opens it in a loop; no open ever returns the outside file's contents.
- **Verification:** `cargo test -p backr-core` passes with the new tests.

### U2. Read-only HTTP server

- **Goal:** Serve listings and files from an injected root with a start/stop handle.
- **Requirements:** R1, R2, R3, R5, R6, R11, R16, R17
- **Dependencies:** U1
- **Files:**
  - `crates/backr-core/src/read_share/server.rs` (new; accept loop, connection handling, handle type; tests colocated)
  - `crates/backr-core/src/read_share/http.rs` (new; request-head parsing and response-head writing; tests colocated)
  - `crates/backr-core/src/read_share/listing.rs` (new; JSON and HTML rendering; tests colocated)
- **Approach:** A start function takes the root path and a port, binds `0.0.0.0:<port>` (port 0 in tests), spawns the accept thread, and returns a handle exposing the bound port and a stop method. A bind failure is returned to the caller. The accept loop and stop behave as in KTD13. The start function also takes the mount check from KTD11 as a parameter. Each connection follows the request-handling flow above. Listings read one directory level, never recurse, and sort directories first then by name. HTML output escapes names and uses each entry's `href`. `HEAD` returns the same head with no body. Every response carries the KTD10 and KTD12 headers.
- **Patterns to follow:** `PairingRuntime` in `crates/backr-core/src/pairing/mod.rs` for the handle shape only; the server itself is new code per KTD2.
- **Test scenarios:** (integration, against a server on an ephemeral port over a temp root)
  - `GET /` returns JSON listing the project directories, each with an `href`.
  - `GET /` with `Accept: text/html` returns HTML containing a link per project.
  - `GET` on a file returns its exact bytes, a matching `Content-Length`, `application/octet-stream`, and a `Content-Disposition` that is exactly `attachment`.
  - `HEAD` on a file returns the same headers and an empty body.
  - `POST`, `PUT`, `DELETE`, `PATCH` on an existing file each return 405 with `Allow: GET, HEAD`, and the file's content and mtime are unchanged.
  - A `POST` with a large body gets 405 without the body being read.
  - `GET` on a missing path returns 404.
  - `GET` on a directory without a trailing slash returns 301 to the slashed path.
  - `GET /dir/?x=1` serves the listing; the query is ignored.
  - `GET` through any symlink returns 403, and the symlink appears in its parent listing as kind `symlink`.
  - `GET` on a FIFO returns 403 promptly, and it is listed as kind `other`.
  - `GET` on a file with mode 000 returns 403.
  - A request with `Host: evil.example` returns 403; `Host: 127.0.0.1:<port>` and the machine's hostname succeed.
  - No response contains an `Access-Control-Allow-Origin` header; all contain `X-Content-Type-Options: nosniff` and exactly one `Server: backr-read-share/<version>`.
  - A directory entry named `<script>` appears escaped in the HTML listing.
  - Entries named `javascript:alert(1)`, `a"b`, and a name containing CR LF each get an `href` starting with `/` with those bytes percent-encoded, and fetching each returns a well-formed response with no extra header.
  - A directory whose name contains CR LF, requested without a trailing slash, returns a 301 whose `Location` contains no raw control byte.
  - The HTML listing of a subdirectory links to its parent; `symlink` and `other` entries are not links.
  - A request head larger than 8 KiB is rejected; a connection that sends nothing is closed after the head timeout.
  - A client that opens a large file and stops reading is dropped after the chunk deadline, and a second client is served meanwhile.
  - A client that reads a few bytes per second is dropped after the chunk deadline.
  - With 4 connections held open from one address, a 5th from that address gets 503. (The 16-total cap is tested through a server built with a smaller cap, since every test peer is loopback.)
  - The peer-address rule is unit-tested as a pure function: `192.168.1.5`, `10.0.0.1`, `172.16.0.1`, `169.254.1.1`, and `127.0.0.1` pass; `8.8.8.8` and `100.64.0.1` fail.
  - Stop while a transfer is stalled returns within one second, a new connection to the port is refused immediately afterwards, and a new server can bind the same port straight away.
  - A file truncated mid-transfer results in a short body and a closed connection, never padding.
  - Starting a second server on a port already in use returns an error.
  - With the root directory removed after start, `GET /` returns 503.
  - With the injected mount check reporting the mount gone, `GET /` returns 503.
- **Verification:** The integration tests pass; a search of `crates/backr-core/src/read_share/` finds no write, create, remove, or rename filesystem call outside `settings.rs`.

### U3. Daemon lifecycle and IPC

- **Goal:** `backrd` owns the server: starts it at boot when enabled, and starts or stops it on request.
- **Requirements:** R7, R9, R11, R13, R18
- **Dependencies:** U2
- **Files:**
  - `crates/backrd/src/read_share.rs` (new; controller with start-if-enabled, enable, disable, status; tests colocated)
  - `crates/backrd/src/daemon_state.rs` (controller slot behind the KTD14 mutex)
  - `crates/backrd/src/ipc/handlers.rs` (three dispatch entries, thin handlers, fix the stale handler-count comment)
  - `crates/backrd/src/main.rs` (startup call right after `start_scheduler_if_configured`, header comment)
- **Approach:** The controller takes the settings path, an optional `backup_root`, and the port as parameters, so tests drive it against a temp directory and port 0 without touching `XDG_CONFIG_HOME` or the host marker. Handlers supply the real values: the default settings path and the uncached host marker (KTD11). `get_read_share_status` returns the R18 state, port, the machine's private and link-local IPv4 addresses (via `if-addrs`), the last start error, the unreadable-settings flag, and `notice_dismissed`. A third method, `dismiss_read_share_notice`, sets that flag. `set_read_share_enabled` reads its boolean from the named key `enabled`. Enabling binds within the request (KTD14), records whether the root is a mount point, and persists `enabled = true` only on success; a bind failure is the IPC error response itself (R11). A host whose root is currently missing can still enable: the port opens and status reports storage not available. Disabling stops the server, then persists. Both return `InvalidInput` on a machine with no host marker, so a client daemon never opens the port. At daemon start, a host with `enabled = true` starts the server; a failure is logged and reported through status, and the daemon keeps running.
- **Patterns to follow:** `pairing_runtime` in `crates/backrd/src/daemon_state.rs`; `handle_start_pairing` and `handle_stop_pairing` in `crates/backrd/src/ipc/handlers.rs`; `hydrate_config_from_disk` for load-at-start.
- **Test scenarios:** (controller tests, temp settings path and temp root)
  - Enable on a free port: status reports serving, and the settings file reads `enabled = true`.
  - Enable when the port is taken: the call errors, status reports off, and the settings file still reads `enabled = false`.
  - Disable while running: the port closes and the settings file reads `enabled = false`.
  - Enable twice in a row: the second call succeeds without a second bind.
  - Ten concurrent mixed enable and disable calls: afterwards the settings file and the port state agree.
  - Start-if-enabled with `enabled = true` on disk brings the server up; with `enabled = false` it binds nothing.
  - Start-if-enabled with `enabled = true` and the port taken: status reports "on but failed to start" with the error, and the function returns normally.
  - Enabled with a root that does not exist: the port binds and status reports "storage not available".
  - Enabled on a root recorded as a mount point, with the injected mount check then reporting it gone: status reports "storage not available".
  - Settings path made unwritable, then disable: the call returns an error, the port is closed, and status reports off.
  - Disable then enable immediately on the same port succeeds.
  - No `backup_root` supplied: both operations return the not-a-host error and bind nothing.
  - Parameter parsing (a plain function over the shared request struct, since `handlers.rs` has no test harness): `{"enabled": true}` is honoured; a call missing the key is an error, not a silent false.
- **Verification:** `cargo test -p backrd` passes; on a dev machine with `BACKR_HOST_BACKUP_ROOT` set, enabling over IPC makes `curl` to the port return a listing, and after `systemctl --user restart backrd` it is back without another toggle.

### U4. Host GUI toggle

- **Goal:** The switch the user asked for, shown at init and afterwards.
- **Requirements:** R8, R10, R11, R18
- **Dependencies:** U3
- **Files:**
  - `src/components/host/ReadShareToggle.svelte` (new)
  - `src/components/host/HostSetupGuide.svelte` (add as an optional step before "Run the first backup")
  - `src/components/host/HostSettingsView.svelte` (add as a section)
  - `src/components/host/HostDashboardView.svelte` (one-time notice)
  - `src/types/readShare.ts` (new; mirrors the U1 types)
  - `src/lib/commands.ts` (three wrappers)
  - `src/lib/devMock/backend.ts` (exported `mockGetReadShareStatus`, `mockSetReadShareEnabled`, and `mockDismissReadShareNotice` over module-level state)
  - `src-tauri/src/commands/host_cmd.rs`, `src-tauri/src/lib.rs` (three proxy commands, registered)
- **Approach:** One component owns the switch, the R10 warning, the read addresses, and the status messages. Both views embed it unchanged. The warning is always visible directly above the switch, on or off; there is no separate confirmation dialog. The component fetches status on mount, after its own toggle call, and when the window regains focus, which is how a change made from the CLI shows up.

  | State | Switch | Shown below the switch |
  |---|---|---|
  | Loading status | disabled | nothing |
  | Status call failed | disabled | the error and a "Try again" action |
  | Off | off | nothing |
  | Toggling | disabled, keeps its previous position | "Turning on…" or "Turning off…" |
  | On and serving | on | one copyable `http://<ip>:<port>/` line per address, or "No network address found" when there is none; a line saying a firewall must allow the port; a line saying the share is only up while this user is logged in |
  | On, storage not available | on | "Backup storage is not available. Nothing is being served." |
  | On, failed to start | on | the start error and a "Try again" action |
  | Enable failed | returns to off | the error from the call |
  | Settings file unreadable | as reported | "The share settings file could not be read. Defaults are in use." in addition to the row above |

  In the setup guide the step is optional: it starts off, is labelled optional, and never blocks the following step. `HostDashboardView.svelte` shows the setup guide only until the first snapshot exists, and the real host already has backups, so the dashboard also shows a dismissible notice linking to the settings section while the share is off and `notice_dismissed` is false. Dismissing it, or switching the share on from anywhere, sets the flag in `host_share.toml`, so the notice never returns. The switch is a `role="switch"` button with a visible label and the warning as its description; status and error text sit in a live region; copy actions are buttons that confirm in text. The types and the mock change land in this unit together with the wrappers.
- **Patterns to follow:** `PairingPanel.svelte` embedded in both host views; the proxy shape in `src-tauri/src/commands/host_cmd.rs`; panel and label classes in `HostSettingsView.svelte`; Svelte 5 runes and `onclick`.
- **Test scenarios:**
  - Test expectation: none automated — the repo has no frontend test runner. Covered by `pnpm check` and a manual pass under `pnpm tauri:dev:mock`: each row of the state table is reached through the mock and matches; the dashboard notice appears on a populated host, links to settings, and stays gone after dismissal and after a toggle; the switch and copy actions work by keyboard alone.
- **Verification:** `pnpm check` is clean; in host mode against a real daemon, flipping the switch opens and closes the port.

### U5. `backr share` CLI

- **Goal:** Control the toggle from a host shell and read a share from any machine.
- **Requirements:** R12, R13
- **Dependencies:** U3 for `on|off|status`; U2 for `ls|get`
- **Files:**
  - `crates/backr-core/src/read_share/client.rs` (new; `ureq` fetch of listings, files, and the probe; tests colocated)
  - `crates/backr-cli/src/share.rs` (new; argument handling and output)
  - `crates/backr-cli/src/main.rs` (subcommand, header mapping comment, skip `auto_update_tick` for `share ls|get`)
  - `crates/backr-cli/src/output.rs` (listing formatter)
- **Approach:** `status`, `on`, and `off` call the U3 IPC methods and print the addresses or error. `ls [path]` prints one entry per line with kind, size, modified time, and name, and honours the global `--json`; when stdout is a terminal, control characters in names are escaped. `get <path>` writes into the current directory under the path's final name only, never recreating remote directories; `-o <file>` picks another name and `-o -` writes to stdout. It refuses to write binary data to a terminal, refuses to overwrite an existing file without `--force`, downloads to a temporary name beside the target, and renames only after the byte count matches `Content-Length`. Both read commands resolve the host from `--host`, else `remote.host` via `backr_core::config::load_config()`, else exit naming the flag; `--port` overrides 22257. The client builds its own `ureq` agent with a connect timeout and no overall deadline, so a multi-gigabyte download is not cut off, and a stalled download still ends: `get` aborts when no bytes arrive for 30 seconds. Whether `ureq` 3 offers that as a per-read timeout or it needs a watchdog around the body reader is checked against the `ureq` 3 docs at the start of this unit. Calls run inside `spawn_blocking`. The fetch reports three outcomes: a Backr share, no answer, or something else answering on that port. A 403 from a Backr share on `/` is reported as "host name not accepted, use the IP address" (KTD12).
- **Patterns to follow:** `AutoupdateArgs` and `AutoupdateAction` in `crates/backr-cli/src/main.rs` for the subcommand shape; `crates/backr-core/src/update/release.rs` for `ureq` 3 usage, without reusing its private agent or its 60-second global timeout.
- **Test scenarios:** (client tests in `backr-core`, against a U2 server on an ephemeral port)
  - Listing `/` returns the project names.
  - Fetching a file returns bytes identical to the source.
  - Entries named with a space, `#`, `?`, and `%` are fetched correctly by following `href`.
  - A 404 surfaces as a not-found error naming the path.
  - A connection refused surfaces as "no answer".
  - A response lacking the Backr `Server` header surfaces as "not a Backr share".
  - A body shorter than `Content-Length` surfaces as an error and leaves no file at the target name.
  - Download to an existing target fails without force and leaves the file unchanged.
  - A target path given as `a/b/c.txt` writes `c.txt`.
  - A server that sends half a file and then goes silent makes the download fail within the idle limit (shortened for the test).
  - The listing formatter escapes an ESC byte in a name for terminal output and leaves it intact for JSON.
- **Verification:** From the laptop, `backr share ls` against the host lists the same projects as `ls /srv/backr`, and a fetched file matches its local source by checksum.

### U6. Client settings: read address row

- **Goal:** The client app shows where the host's share is and whether it answers.
- **Requirements:** R14
- **Dependencies:** U5 (reuses the client probe)
- **Files:**
  - `crates/backrd/src/ipc/handlers.rs` (`probe_read_share` handler)
  - `src-tauri/src/commands/config_cmd.rs`, `src-tauri/src/lib.rs` (proxy command)
  - `src/lib/commands.ts`, `src/lib/devMock/backend.ts` (`mockProbeReadShare`), `src/types/readShare.ts`
  - `src/components/settings/ClientSettingsView.svelte` (one read-only row)
- **Approach:** `probe_read_share` sends `HEAD /` to `remote.host` on port 22257 with a two-second timeout, inside `spawn_blocking`, and returns the address plus one of three states. The row shows "Checking…" while the probe runs, then one of: the address with a copy action when a Backr share answers; "No answer at `<address>`. The share may be off on the host, the host may be offline, or it may use a custom port." when nothing does; "Something else is using `<address>`" otherwise; or the error text if the call itself fails. A "Check again" action re-runs the probe. It has no switch. The client cannot learn a port override, so a host on a non-default port shows "No answer"; the README says so.
- **Patterns to follow:** the "Software updates" panel in `ClientSettingsView.svelte`; `handle_test_connection` in `crates/backrd/src/ipc/handlers.rs`.
- **Test scenarios:** (probe function tests in `backr-core`)
  - Probe against a running U2 server reports a Backr share with the right address.
  - Probe against a closed port reports no answer within the timeout.
  - Probe against a plain TCP listener that replies with a different `Server` header reports something else.
  - Handler with no client config returns the not-configured error.
- **Verification:** With the host toggle on, the client settings row shows the address; turning the toggle off and reopening settings shows "No answer".

### U7. Docs and release

- **Goal:** Document the feature and publish it.
- **Requirements:** R15
- **Dependencies:** U1–U6 committed and `cargo test`, `cargo clippy`, and `pnpm check` green; the host trial below passed
- **Files:**
  - `README.md` (feature section: the exposure warning, port 22257/tcp, the manual firewall step, the login-session lifetime from R9, the port-override limitation, addressing the host by IP)
  - `CLAUDE.md` (subsystem note; IPC method list)
  - `crates/backr-core/src/pairing/listener.rs`, `src/types/error.ts` (correct stale header comments noticed while reading)
  - `Cargo.toml`, `Cargo.lock` (version 0.2.4, via `scripts/release.sh`)
- **Approach:** Before tagging, try the build on the real host, because it differs from any dev setup: `backr`-owned files with laptop-preserved modes, a mount-point root, and a login-scoped service. Build `backrd` and `backr` from the working tree, install them for the host's desktop user, restart the daemon, and run steps 2 and 3 of the operational notes against `/srv/backr`. This needs the user at a terminal on the host; the paired key cannot do it. Then follow "Cutting & pushing a release" in `CLAUDE.md`: bump with `scripts/release.sh`, push `main`, push the tag, and watch the workflow to completion. No change to `.github/workflows/release.yml` is needed because no binary or asset name is added (KTD1).
- **Test scenarios:**
  - Test expectation: none — docs and version bump only.
- **Verification:** The workflow run for the tag succeeds; the GitHub Release for `v0.2.4` is marked latest and carries the three `*-linux-x86_64` assets and `SHA256SUMS`; `backr update --check` on the laptop reports it.

---

## Scope Boundaries

- No authentication, access code, or allow-list. The toggle is the only control.
- No TLS. Traffic is plain HTTP on the local network.
- No write, restore, delete, or backup-trigger operation on the share port.
- The client cannot switch the host's share on or off.
- Symlinks inside snapshots are not served (KTD4).
- Peers with public addresses are not answered, so the share is not reachable through a port-forward or from a public network the host has joined.
- macOS hosts are not targeted; the descriptor walk is written for Linux.

### Deferred to Follow-Up Work

- Marking snapshots that are still being written, which needs the client to write a completion marker on the host when a project's rsync succeeds.
- Keeping the share up with nobody logged in (enabling lingering for the host's user service, or a system unit).
- An installer flag in `scripts/setup-backup-host.sh` to enable the share at install time and open the port on an active UFW or firewalld.
- Telling clients the host's port override, and mDNS advertisement of the share.
- HTTP `Range` requests and resumable downloads.
- Downloading a whole snapshot or directory as one archive.
- IPv6 binding.
- A "Software updates" panel in the host GUI.

---

## Risks & Dependencies

| Risk | Mitigation |
|---|---|
| Every device on the network can read all backed-up source, including `.env` files, keys, and dotfiles. | Accepted by the user. Off by default (R7); explicit warning at every toggle (R10). Nothing else limits it (KTD9). |
| A paired laptop plants a symlink or swaps a path to make the host serve the desktop user's home. | Descriptor walk with `O_NOFOLLOW` at every component and serve-what-was-statted (KTD4); swap-race test in U1. |
| A web page in a LAN browser reads the share by DNS rebinding or cross-origin fetch. | `Host` allow-list, no CORS headers, `nosniff`, attachment disposition (KTD12). |
| Slow or stalled readers exhaust the server or block turning it off. | Total and per-peer connection caps, wall-clock chunk deadline, stop that joins only the accept thread (KTD13). |
| A planted file name injects a response header or a script link. | No file name is ever written to a header; `Location` is re-encoded; every `href` is root-absolute and percent-encoded (KTD7, KTD12); tests in U2. |
| The host joins another network, or the router forwards the port. | Only private, link-local, and loopback peers are answered (R1). Another private network the host joins can still read the share while it is on; the README says to switch it off before taking the host elsewhere. |
| Backup disk not mounted: the share would serve the empty mount-point directory as if there were no backups. | The mount state recorded at enable time is re-checked on every request and status call (KTD11, R18). |
| A hand-written HTTP server has parsing bugs. | Request head parsed by `httparse`; one request per connection; bodies never read; size and time limits; every limit has a U2 test. |
| The share is down after a reboot until the desktop user logs in. | Stated in R9, the toggle text, and the README. Lingering is deferred. |
| A host with an active firewall blocks the port, so the toggle looks on but nothing connects. | The toggle text and README name 22257/tcp. The current host has no active firewall. |
| A non-Arch host installed the GUI as an AppImage, which `backr update` does not replace, so the toggle never appears there. | `backr share on` works without the GUI on any host. The current host has the native binary. |
| Port 22257 is already in use on some host. | Enabling fails visibly (R11); the port is overridable in `host_share.toml` (KTD5). |
| A file read during a running backup is incomplete, and rsync's temporary files show up in listings. | A transfer sends exactly the announced length or fails. Listings do not mark running snapshots; that is deferred. |
| A host set up with a `backup_root` under a directory the `backr` SSH user can write lets a paired laptop replace an ancestor of the root. | Not the case on the current host (`/srv` is root-owned). The README says to keep `backup_root` under a root-owned directory. |
| Files backed up with owner-only modes return 403, so parts of a snapshot are unreachable through the share. | Expected (KTD9); the CLI names the path in the error. |
| The first self-update of this host fails or the new GUI does not start. | The pre-tag host trial in U7 exercises the daemon and CLI there first; `scripts/setup-backup-host.sh` remains the fallback and preserves host config. |

---

## Documentation / Operational Notes

After the release is published:

1. On the host, as the desktop user, run `backr update`, then confirm the daemon actually restarted onto the new build before testing. The key-based `backr` SSH account cannot do this. `backr autoupdate on` does not work on a host, so host updates stay manual.
2. Turn the share on from the host app or with `backr share on`.
3. From the laptop, confirm: the port answers a listing, a `POST` returns 405, and `nmap` shows the port open. Turn the share off and confirm the port is closed.
4. On the laptop, run `backr update` to get the `backr share` commands and the settings row.

---

## Sources / Research

- `crates/backr-core/src/pairing/listener.rs` — the existing `tiny_http` server; its shutdown and timeout limits are why KTD2 does not reuse it.
- `crates/backr-core/src/host_config.rs` — host marker and its `OnceLock` cache (KTD11).
- `crates/backrd/src/ipc/handlers.rs` — method dispatch table, host-mode handlers, `handle_resolve_shell_bootstrap`.
- `crates/backrd/src/daemon_state.rs` — `pairing_runtime` slot as the model for the controller slot.
- `crates/backrd/src/scheduler.rs` — `start_scheduler_if_configured`, called from `crates/backrd/src/main.rs`; the startup hook goes right after it.
- `src-tauri/src/ipc_client.rs` — 20-second GUI IPC idle timeout, which is why stop must not join transfers; one socket per call with no event channel (KTD14); error-kind string mapping (KTD16).
- `crates/backr-core/src/backup/rsync.rs` — snapshots are written straight into their final directory with no completion marker.
- `src/components/host/HostDashboardView.svelte` — shows the setup guide only until the first snapshot exists (R8 notice).
- `scripts/backrd.service.template` — `PartOf=graphical-session.target`, the source of the R9 login-session lifetime.
- `scripts/setup-backup-host.sh` — `install_backrd_daemon_service_for_user` confirms `backrd` and the `backr` CLI are installed on the host for the desktop user.
- Host inspection on 2026-11-28: `backrd` runs as the desktop user; snapshot files are mode 664 and directories 775, owned by `backr`; only port 22 listens on the network; no firewall manager is active; architecture is `x86_64`.
- Past fixes that set rules here: IPC contract drift (639b7d4, d23f3c8, 6eea4de), bind errors returned inline (3958376), daemon state hydrated at start (1e231cd), `#[serde(default)]` on new config (35266c6), no blocking on Tokio mutexes from OS threads (3f2a47d), verify after a real daemon restart (01244ff), watch the tag build (04de41e).
- `docs/plans/2026-06-30-001-feat-client-update-flow-plan.md` — release pipeline and asset naming this plan relies on.
